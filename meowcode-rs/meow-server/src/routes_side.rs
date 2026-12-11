//! 侧栏会话：只依赖磁盘 + `state.json` 的三条路由。
//!
//! Node 的侧栏是第二套 `AgentRuntime`（`ensureSideRuntime()`），会话文件落在
//! `sessions/side/`，独立指针是 `state.json` 的 `sideLastSessionFile`。这族路由里
//! 能脱离活跃 runtime 的只有「按指针重放会话文件」的部分：
//!
//! | Node | 方法 + 路径 | 依赖 | Rust |
//! |---|---|---|---|
//! | `server.ts:5141` | `POST /side/session/new` | `side.isRunning` / 新运行时会话 / provider 热切换 | 跳过 |
//! | `server.ts:5168` | `GET /side/session` | 会话文件 + `state.json` + provider 配置；`compacting` 是运行时状态 | 接管 |
//! | `server.ts:5189` | `GET /side/session/messages` | 纯会话文件投影 | 接管 |
//! | `server.ts:5199` | `POST /side/session/prompt` | 起真实回合（LLM / 审批 / SSE） | 跳过 |
//! | `server.ts:5258` | `POST /side/session/queue/remove` | 内存 `promptQueue` | 跳过 |
//! | `server.ts:5272` | `POST /side/session/queue/reorder` | 内存 `promptQueue` | 跳过 |
//! | `server.ts:5295` | `POST /side/session/queue/edit` | 内存 `promptQueue` | 跳过 |
//! | `server.ts:5314` | `POST /side/session/recovered/discard` | 会话文件 `recoveredQueue` + 追加一条 removal | 接管 |
//! | `server.ts:5329` | `POST /side/session/steer` | 活跃回合 + 内存队列 | 跳过 |
//! | `server.ts:5349` | `POST /side/session/abort` | 活跃回合的中止旗标 | 跳过 |
//! | `server.ts:5363` | `PUT /side/session/model` | 运行时 provider 对象 | 跳过 |
//! | `server.ts:5379` | `GET /side/session/permissions` | 运行时 `approvalMode`（无会话时只存在内存） | 跳过 |
//! | `server.ts:5384` | `PUT /side/session/permissions` | 审批模式即时生效 + 会话设置 | 跳过 |
//! | `server.ts:5400` | `PUT /side/session/mode` | 会话模式即时生效 + 模式尾注 | 跳过 |
//! | `server.ts:5416` | `GET /side/session/context` | system prompt / 工具目录 / 用量锚点 | 跳过 |
//! | `server.ts:5421` | `POST /side/session/compact` | 调模型压缩上下文 | 跳过 |
//!
//! `server.ts:5355` 的 `POST /side/approval/response` 不在 `/side/session/*` 下，同样要活跃
//! 审批挂起表，未接管。
//!
//! # 与 Node 的口径
//!
//! - `GET /side/session`：Node 读 `sideRuntime.current`（启动时按指针恢复）；Rust 每个请求
//!   重新读 `state.json` 指向的会话文件。Node 的写队列还没刷盘时会少看到最后几条；指针
//!   失效时 Node 在**启动**阶段清掉 `sideLastSessionFile`，Rust 这里不写 `state.json`
//!   （Node 仍然在跑，启动清理由它完成）。Node 的 `switchSession` / `recoverSession` 还会
//!   给中断的回合 / 压缩补 `turn_end` / `recovery` 条目；Rust 只读，不补这些启动恢复写入。
//!   本批 fixtures 的会话都是干净文件（没有未闭合回合 / 压缩）。
//! - `providerId`：Node 是侧 runtime 的 `activeProviderId`（`MEOWCODE_PROVIDERS` +
//!   `MEOWCODE_PROVIDER_ID`，外加 magpie 覆盖层）；Rust 每次都从环境变量重算。运行中
//!   `PUT /side/session/model` 只改 Node 的内存副本，Rust 回落成配置里的选择（该路由未接管）。
//! - `compacting`：Rust 恒为 `false`；侧边正在压缩时 Node 会报 `true`（压缩路由未接管）。
//! - `POST /side/session/recovered/discard`：两边的判定都来自会话文件；Rust 用独立的
//!   `SessionStore` 追加，Node 那份内存 store 不会同步看到这条 removal（与 `/session/title`
//!   等旁路写路由相同的已知边界）。写盘字节与 Node 一致：`parentId` 取最后一条条目的 id。
//!
//! 契约：`meowcode-rs/fixtures/side/cases.json` + `scripts/rust-side-contract.mjs` +
//! `tests/side_session.rs`。

use std::path::{Path, PathBuf};

use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;

use meow_protocol::ErrorBody;
use meow_session::SessionStore;
use meow_session::json::{JsObject, JsString, JsValue};

use crate::{AppState, json_response, json_text};

fn error(status: StatusCode, code: &str, message: impl Into<String>) -> Response {
    json_response(status, &ErrorBody::new(code, message))
}

fn invalid_request(message: impl Into<String>) -> Response {
    error(StatusCode::BAD_REQUEST, "invalid_request", message)
}

fn no_session() -> Response {
    error(StatusCode::NOT_FOUND, "no_session", "No side session.")
}

fn not_recovered() -> Response {
    error(
        StatusCode::NOT_FOUND,
        "not_recovered",
        "Recovered prompt not found.",
    )
}

fn respond(value: JsValue) -> Response {
    match value.stringify() {
        Some(text) => json_text(StatusCode::OK, text),
        None => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "failed to serialize the side session projection",
        ),
    }
}

fn text_of(value: Option<&JsValue>) -> Option<String> {
    value
        .and_then(JsValue::as_string)
        .map(JsString::to_string_lossy)
}

fn entry_kind(entry: &JsValue) -> Option<String> {
    text_of(entry.get("type"))
}

fn header_field<'a>(header: Option<&'a JsValue>, key: &str) -> Option<&'a JsValue> {
    header.and_then(|header| header.get(key))
}

/// `resolveSideSessionFile`（`server.ts:1069`）：只接受 `sessions/side` 顶层的 `.jsonl`。
///
/// 路径先按 Node 的 `path.resolve` 归一化：相对路径基于进程 cwd，`.`/`..` 立刻折叠，
/// Windows 上分隔符统一成 `\`。`state.json` 自己（或任意非 `.jsonl` 文件）不是入口。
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
    // Node 的 `relative.startsWith("..")` 连 `..name.jsonl` 也拒绝（即使它就在 side 目录里）。
    if name.starts_with("..") || !name.ends_with(".jsonl") {
        return None;
    }
    Some(resolved_path)
}

struct SideSession {
    file_path: PathBuf,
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
        file_path,
        entries: store.entries().to_vec(),
    })
}

// ---------------------------------------------------------------------------
// provider（`GET /side/session` 的 providerId）
// ---------------------------------------------------------------------------

fn providers_from_env() -> Vec<serde_json::Value> {
    crate::provider_registry::providers()
}

/// `^https?:\/\/(127\.0\.0\.1|localhost|\[::1\])(:\d+)?(\/|$)`。
fn is_loopback_base_url(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    for host in [
        "http://127.0.0.1",
        "http://localhost",
        "http://[::1]",
        "https://127.0.0.1",
        "https://localhost",
        "https://[::1]",
    ] {
        let Some(rest) = lower.strip_prefix(host) else {
            continue;
        };
        if rest.is_empty() || rest.starts_with('/') {
            return true;
        }
        let Some(port) = rest.strip_prefix(':') else {
            continue;
        };
        let digits = port.split('/').next().unwrap_or_default();
        if !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit()) {
            return true;
        }
    }
    false
}

/// `readMagpieProviders()` 里与「选中哪个 provider」有关的部分：id / enabled。
fn magpie_providers() -> Vec<serde_json::Value> {
    let Ok(file) = std::env::var("MEOWCODE_MAGPIE_FILE") else {
        return Vec::new();
    };
    if file.is_empty() {
        return Vec::new();
    }
    let Ok(raw) = std::fs::read_to_string(file) else {
        return Vec::new();
    };
    let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return Vec::new();
    };
    let Some(list) = parsed.get("providers").and_then(|value| value.as_array()) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut seen = Vec::new();
    for item in list {
        let Some(record) = item.as_object() else {
            continue;
        };
        let id = record
            .get("id")
            .and_then(|value| value.as_str())
            .map(str::trim)
            .unwrap_or_default();
        let model = record
            .get("model")
            .and_then(|value| value.as_str())
            .map(str::trim)
            .unwrap_or_default();
        let base_url = record
            .get("baseUrl")
            .and_then(|value| value.as_str())
            .map(str::trim)
            .unwrap_or_default();
        if !id.starts_with("magpie/")
            || model.is_empty()
            || !is_loopback_base_url(base_url)
            || seen.iter().any(|seen_id| seen_id == id)
        {
            continue;
        }
        seen.push(id.to_owned());
        let mut provider = JsObject::new();
        provider.set("id", JsValue::from(id));
        provider.set(
            "enabled",
            JsValue::Bool(record.get("enabled").and_then(|value| value.as_bool()) != Some(false)),
        );
        out.push(serde_json::Value::Object(
            provider
                .iter()
                .map(|(key, value)| (key.to_owned(), js_to_serde(value)))
                .collect(),
        ));
    }
    out
}

fn js_to_serde(value: &JsValue) -> serde_json::Value {
    serde_json::from_str(&value.stringify().unwrap_or_else(|| "null".to_owned()))
        .unwrap_or(serde_json::Value::Null)
}

/// Node 的 `readProvidersFromEnv()`：env 列表 + magpie 覆盖层（同 id 后者胜）。
fn read_providers() -> Vec<serde_json::Value> {
    let mut providers = providers_from_env();
    let magpie = magpie_providers();
    if magpie.is_empty() {
        return providers;
    }
    let ids: Vec<String> = magpie
        .iter()
        .filter_map(|provider| provider.get("id").and_then(|value| value.as_str()))
        .map(str::to_owned)
        .collect();
    providers.retain(|provider| {
        provider
            .get("id")
            .and_then(|value| value.as_str())
            .is_none_or(|id| !ids.iter().any(|magpie_id| magpie_id == id))
    });
    providers.extend(magpie);
    providers
}

/// `activeProviderId` getter：配置项（启用）→ 第一个启用的 → 列表第一个。
fn active_provider_id() -> String {
    let providers = read_providers();
    let provider_id = std::env::var("MEOWCODE_PROVIDER_ID").unwrap_or_default();
    let enabled = |provider: &&serde_json::Value| {
        provider.get("enabled").and_then(|value| value.as_bool()) != Some(false)
    };
    let chosen = providers
        .iter()
        .find(|provider| {
            enabled(provider)
                && provider.get("id").and_then(|value| value.as_str()) == Some(provider_id.as_str())
        })
        .or_else(|| providers.iter().find(enabled))
        .or_else(|| providers.first());
    chosen
        .and_then(|provider| provider.get("id"))
        .and_then(|value| value.as_str())
        .unwrap_or_default()
        .to_owned()
}

// ---------------------------------------------------------------------------
// 会话文件投影
// ---------------------------------------------------------------------------

/// `normalizeApprovalMode`（`types.ts:775`）：`"default"` 读回 `"ask"`，未知值回 `"auto"`。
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
    match value
        .as_ref()
        .and_then(JsValue::as_string)
        .map(|mode| mode.to_string_lossy())
    {
        Some(mode) if mode == "default" => "ask".to_owned(),
        Some(mode) if matches!(mode.as_str(), "read-only" | "ask" | "auto" | "full") => mode,
        _ => "auto".to_owned(),
    }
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
    match value
        .as_ref()
        .and_then(JsValue::as_string)
        .map(|mode| mode.to_string_lossy())
    {
        Some(mode) if mode == "plan" || mode == "goal" => mode,
        _ => "default".to_owned(),
    }
}

/// `lastTurn` getter：最后一条 `turn_end`，`{ status, error? }`。
fn last_turn(entries: &[JsValue]) -> JsValue {
    for entry in entries.iter().rev() {
        if entry_kind(entry).as_deref() != Some("turn_end") {
            continue;
        }
        let mut turn = JsObject::new();
        turn.set(
            "status",
            entry.get("status").cloned().unwrap_or(JsValue::Undefined),
        );
        if let Some(message) = entry.get("error").filter(|value| value.is_truthy()) {
            turn.set("error", message.clone());
        }
        return JsValue::Object(turn);
    }
    JsValue::Null
}

/// `recoveredQueue` getter：未被移除、也未被 `turn_start` 交付的排队消息。
fn recovered_queue(entries: &[JsValue]) -> Vec<JsValue> {
    let removed: Vec<&JsValue> = entries
        .iter()
        .filter(|entry| entry_kind(entry).as_deref() == Some("queued_prompt_removed"))
        .filter_map(|entry| entry.get("queueId"))
        .collect();
    let delivered: Vec<&JsValue> = entries
        .iter()
        .filter(|entry| entry_kind(entry).as_deref() == Some("turn_start"))
        .filter_map(|entry| entry.get("queueId"))
        .filter(|value| value.is_truthy())
        .collect();

    let mut queue: Vec<(JsValue, JsValue)> = Vec::new();
    for entry in entries {
        if entry_kind(entry).as_deref() != Some("queued_prompt") {
            continue;
        }
        let queue_id = entry.get("queueId").cloned().unwrap_or(JsValue::Undefined);
        let text = entry.get("text").cloned().unwrap_or(JsValue::Undefined);
        if removed.contains(&&queue_id) || delivered.contains(&&queue_id) {
            continue;
        }
        if let Some(slot) = queue.iter_mut().find(|(existing, _)| existing == &queue_id) {
            slot.1 = text;
        } else {
            queue.push((queue_id, text));
        }
    }
    queue
        .into_iter()
        .map(|(id, text)| {
            let mut item = JsObject::new();
            item.set("id", id);
            item.set("text", text);
            JsValue::Object(item)
        })
        .collect()
}

/// `session.messages` getter：只留 `message` 条目，非空 images / documents 整键剥掉。
fn projected_messages(entries: &[JsValue]) -> JsValue {
    let mut out = Vec::new();
    for entry in entries {
        if entry_kind(entry).as_deref() != Some("message") {
            continue;
        }
        let Some(message) = entry.get("message") else {
            continue;
        };
        let images = message.get("images").map(JsValue::js_length).unwrap_or(0);
        let documents = message
            .get("documents")
            .map(JsValue::js_length)
            .unwrap_or(0);
        if images == 0 && documents == 0 {
            out.push(message.clone());
            continue;
        }
        let mut stripped = message.as_object().cloned().unwrap_or_default();
        stripped.set("images", JsValue::Undefined);
        stripped.set("documents", JsValue::Undefined);
        out.push(JsValue::Object(stripped));
    }
    JsValue::Array(out)
}

struct CompactionPoint {
    /// 由 `compaction_started` 开出的点：输出键序 `messageIndex, status, summary?`；
    /// 由单独的 summary 条目开出的点：`messageIndex, summary?, status`。
    from_start: bool,
    id: Option<JsValue>,
    message_index: JsValue,
    summary: Option<JsValue>,
    status: JsValue,
}

/// `compactionPoints` getter（`session-store.ts:1305`）。
fn compaction_points(entries: &[JsValue]) -> Vec<CompactionPoint> {
    let mut points: Vec<CompactionPoint> = Vec::new();
    let mut started: Vec<(JsValue, usize)> = Vec::new();
    let mut message_count = 0.0_f64;

    for entry in entries {
        match entry_kind(entry).as_deref() {
            Some("message") => message_count += 1.0,
            Some("compaction_started") => {
                let id = entry
                    .get("compactionId")
                    .cloned()
                    .unwrap_or(JsValue::Undefined);
                let message_index = entry
                    .get("messageIndex")
                    .filter(|value| !matches!(value, JsValue::Undefined | JsValue::Null))
                    .cloned()
                    .unwrap_or(JsValue::Number(message_count));
                let index = points.len();
                if let Some(slot) = started.iter_mut().find(|(existing, _)| existing == &id) {
                    slot.1 = index;
                } else {
                    started.push((id.clone(), index));
                }
                points.push(CompactionPoint {
                    from_start: true,
                    id: Some(id),
                    message_index,
                    summary: None,
                    status: JsValue::from("interrupted"),
                });
            }
            Some("compaction_summary") | Some("native_compaction") => {
                let summary = entry.get("summary").cloned().unwrap_or(JsValue::Undefined);
                let mut attached = false;
                for point in points.iter_mut().rev() {
                    if point.id.as_ref().is_some_and(JsValue::is_truthy)
                        && !point.summary.as_ref().is_some_and(JsValue::is_truthy)
                    {
                        point.summary = Some(summary.clone());
                        attached = true;
                        break;
                    }
                    if point.summary.as_ref().is_some_and(JsValue::is_truthy) {
                        break;
                    }
                }
                if !attached {
                    points.push(CompactionPoint {
                        from_start: false,
                        id: None,
                        message_index: JsValue::Number(message_count),
                        summary: Some(summary),
                        status: JsValue::from("completed"),
                    });
                }
            }
            Some("compaction_end") => {
                let id = entry
                    .get("compactionId")
                    .cloned()
                    .unwrap_or(JsValue::Undefined);
                if let Some((_, index)) = started.iter().find(|(existing, _)| existing == &id) {
                    points[*index].status =
                        entry.get("status").cloned().unwrap_or(JsValue::Undefined);
                }
            }
            _ => {}
        }
    }
    points
}

fn compaction_points_json(points: &[CompactionPoint]) -> JsValue {
    JsValue::Array(
        points
            .iter()
            .map(|point| {
                let mut object = JsObject::new();
                object.set("messageIndex", point.message_index.clone());
                if !point.from_start {
                    if let Some(summary) = point
                        .summary
                        .as_ref()
                        .filter(|value| !matches!(value, JsValue::Undefined))
                    {
                        object.set("summary", summary.clone());
                    }
                }
                object.set("status", point.status.clone());
                if point.from_start {
                    if let Some(summary) = point
                        .summary
                        .as_ref()
                        .filter(|value| !matches!(value, JsValue::Undefined))
                    {
                        object.set("summary", summary.clone());
                    }
                }
                JsValue::Object(object)
            })
            .collect(),
    )
}

/// `lastCompaction`：最后一个 `summary !== undefined` 的压缩点。
fn last_compaction(points: &[CompactionPoint]) -> JsValue {
    for point in points.iter().rev() {
        let Some(summary) = point
            .summary
            .as_ref()
            .filter(|value| !matches!(value, JsValue::Undefined))
        else {
            continue;
        };
        let mut object = JsObject::new();
        object.set("messageIndex", point.message_index.clone());
        object.set("summary", summary.clone());
        return JsValue::Object(object);
    }
    JsValue::Null
}

// ---------------------------------------------------------------------------
// 路由
// ---------------------------------------------------------------------------

/// `GET /side/session`（`server.ts:5168`）。
pub async fn side_session(State(state): State<AppState>) -> Response {
    let Some(current) = load_side_session(&state) else {
        return no_session();
    };
    let header = current.entries.first();
    let mut object = JsObject::new();
    object.set(
        "id",
        header_field(header, "id")
            .cloned()
            .unwrap_or(JsValue::Undefined),
    );
    object.set(
        "cwd",
        header_field(header, "cwd")
            .cloned()
            .unwrap_or(JsValue::Undefined),
    );
    object.set(
        "filePath",
        JsValue::from(current.file_path.to_string_lossy().into_owned()),
    );
    object.set("providerId", JsValue::from(active_provider_id()));
    object.set(
        "approvalMode",
        JsValue::from(recovered_approval_mode(&current.entries)),
    );
    object.set(
        "mode",
        JsValue::from(recovered_session_mode(&current.entries)),
    );
    object.set("compacting", JsValue::Bool(false));
    object.set("lastTurn", last_turn(&current.entries));
    object.set(
        "recoveredPrompts",
        JsValue::Array(recovered_queue(&current.entries)),
    );
    respond(JsValue::Object(object))
}

/// `GET /side/session/messages`（`server.ts:5189`）。
pub async fn side_session_messages(State(state): State<AppState>) -> Response {
    let (messages, compaction, compactions) = match load_side_session(&state) {
        Some(current) => {
            let points = compaction_points(&current.entries);
            (
                projected_messages(&current.entries),
                last_compaction(&points),
                compaction_points_json(&points),
            )
        }
        None => (
            JsValue::Array(Vec::new()),
            JsValue::Null,
            JsValue::Array(Vec::new()),
        ),
    };
    let mut object = JsObject::new();
    object.set("messages", messages);
    object.set("compaction", compaction);
    object.set("compactions", compactions);
    respond(JsValue::Object(object))
}

/// `POST /side/session/recovered/discard`（`server.ts:5314`）。
pub async fn side_recovered_discard(State(state): State<AppState>, body: Bytes) -> Response {
    let value: serde_json::Value = if body.is_empty() {
        serde_json::Value::Object(Default::default())
    } else {
        match serde_json::from_slice(&body) {
            Ok(value) => value,
            Err(_) => return invalid_request("Invalid JSON body."),
        }
    };
    let Some(id) = value.get("id").and_then(|id| id.as_str()) else {
        return invalid_request("id must be a non-empty string");
    };
    if meow_store::js::trim_js(id).is_empty() {
        return invalid_request("id must be a non-empty string");
    }
    let Some(current) = load_side_session(&state) else {
        return not_recovered();
    };
    let found = recovered_queue(&current.entries).iter().any(|item| {
        item.get("id")
            .and_then(JsValue::as_string)
            .is_some_and(|item_id| item_id.to_string_lossy() == id)
    });
    if !found {
        return not_recovered();
    }
    let mut store = match SessionStore::load(&current.file_path) {
        Ok(store) => store,
        Err(failure) => return invalid_request(failure.to_string()),
    };
    if let Err(failure) = store.append_queued_prompt_removed(id, "discarded") {
        return invalid_request(failure.to_string());
    }
    if let Err(failure) = store.flush() {
        return invalid_request(failure.to_string());
    }
    let mut object = JsObject::new();
    object.set("discarded", JsValue::Bool(true));
    respond(JsValue::Object(object))
}
