//! 会话写路由。
//!
//! # 第二批
//!
//! `POST /session/new`（↔ `src/server/server.ts:2968`）、`POST /session/switch`（`:3063`）、
//! `PUT /sessions/title`（`:2083`）、`POST /session/export`（`:2760`）、
//! `POST /session/answer`（`:3364`）与 `queue/*`（`:3214` / `:3238` / `:3274`）。
//!
//! 约定与第一批相同：Node 从内存 runtime 读当前会话，Rust 只认 `state.json` 的
//! `lastSessionFile`（与其它会话路由同一口径）。写路径按 Node 的顺序落盘：
//!
//! - `/session/new` 建会话文件（`sessionFileName(cwd, now)` + `wx`）、按需追加
//!   `session_settings`、最后把 `state.json` 指过去；
//! - `/session/switch` 只读会话文件 + 写 `state.json`；响应里的 `messages` 是
//!   `entries.filter(type === "message").map(entry => entry.message)`（Node 的
//!   `SessionStore.messages`，内存里的 base64 已在加载阶段剥掉）；
//! - `/sessions/title` 与 `/session/title` 的差别只在目标文件：前者按 `filePath`，
//!   后者是当前会话；错误码不同（400 `invalid_request` / 404 `rename_failed`）；
//! - `/session/export` 支持 `markdown`（缺省）/ `html` / `json`，内容是
//!   `src/agent/session-export{,-markdown,-html}.ts` 的逐行移植，响应头带 `content-length`。
//!
//! - `/session/new` 带 `worktree: true` 时按 Node 的顺序建 worktree（`autoCleanup` 先按
//!   `maxKeep` 清理旧 worktree）→ 在 worktree 里建会话并写进头部 → 失败时回滚刚建的分支/目录；
//!   主工作区脏时响应多一个 `worktreeDirty: true`。
//!
//! # 刻意没接的部分（照实记录）
//!
//! 1. **`/session/answer` 的作用域**：答案只送进**本进程**的挂起表（[`crate::ask_broker`]）。
//!    Node 里挂起的提问在这里永远等不到答案，所以旁路接管要等 `POST /session/prompt`
//!    一起切（同一个进程里的回合 + 问答才是自洽的）。
//! 2. **`queue/*`**：接在 `routes_prompt` 的排队队列上（`SessionQueue`，↔ Node 的 `promptQueue`）：
//!    排队项可移除 / 排序 / 编辑，改动经会话线程写进会话文件（`queued_prompt` /
//!    `queued_prompt_removed`）。本进程里这条会话还没有排队状态（没投递过 prompt）或队列里没有
//!    该 id → 404 `not_queued`；带 `sessionId` 且不是当前会话 → 404 `session_not_found`。
//!    没进旁路路由表（队列与回合同属一个进程，要和 `POST /session/prompt` 一起切）。
//! 3. **`/session/switch` 对 Node runtime 的影响**：Rust 只写 `state.json`，Node 内存里的
//!    `runtime.current` 不会跟着换。这是旁路阶段的已知边界（与 `/session/rewind` 的派生会话
//!    相同）。
//!
//! # 第一批
//!
//! `POST /session/abort`（↔ `src/server/server.ts:3347`）。
//!
//! Node 的语义：
//! ```text
//! POST /session/abort { sessionId? }
//!   400 invalid_request  sessionId must be a non-empty string   （传了空串）
//!   404 session_not_found  That session is not running.          （找不到 runtime）
//!   200 { success: true }
//! ```
//! 不传 `sessionId` 时用「当前会话」——Node 是 `runtime.current`，Rust 用 `state.json` 的
//! `lastSessionFile` 推出的那一条（与其它会话只读路由同一口径）。
//!
//! 中止由回合线程轮询同一份 [`AbortFlag`](crate::turn_host::AbortFlag) 生效：回合循环在工具
//! 间隙检查、`run_command` 每 10ms 检查并杀进程树、`ask` 模式下的审批等待也每 50ms 检查一次。

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::Response;

use meow_protocol::ErrorBody;
use meow_session::json::{JsObject, JsString, JsValue};
use meow_session::{Clock, CreateOptions, IdSource, SessionStore, SystemClock};

use crate::routes_prompt;
use crate::{AppState, json_response, json_text};

fn error(status: StatusCode, code: &str, message: impl Into<String>) -> Response {
    json_response(status, &ErrorBody::new(code, message))
}

fn invalid_request(message: impl Into<String>) -> Response {
    error(StatusCode::BAD_REQUEST, "invalid_request", message)
}

fn success() -> Response {
    let mut object = meow_session::json::JsObject::new();
    object.set("success", JsValue::Bool(true));
    match JsValue::Object(object).stringify() {
        Some(text) => json_text(StatusCode::OK, text),
        None => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "failed to serialize",
        ),
    }
}

/// 当前会话（`state.json` 的 `lastSessionFile`）的 id。
fn current_session_id(state: &AppState) -> Option<String> {
    let path = meow_store::history::current_session_file(state.inner.catalog.sessions_dir())?;
    let store = SessionStore::load(&path).ok()?;
    store.id().ok()
}

/// `POST /session/abort`。
pub async fn session_abort(State(state): State<AppState>, body: Bytes) -> Response {
    let value: serde_json::Value = if body.is_empty() {
        serde_json::Value::Object(Default::default())
    } else {
        match serde_json::from_slice(&body) {
            Ok(value) => value,
            Err(_) => return invalid_request("Invalid JSON body."),
        }
    };
    let requested = value.get("sessionId").and_then(|id| id.as_str());
    let target = match requested {
        // 传了空串（`sessionId: ""`）是非法请求；不传才是「当前会话」。
        Some(id) if id.trim().is_empty() => {
            return invalid_request("sessionId must be a non-empty string");
        }
        Some(id) => id.trim().to_owned(),
        None => match current_session_id(&state) {
            Some(id) => id,
            None => {
                return error(
                    StatusCode::NOT_FOUND,
                    "session_not_found",
                    "That session is not running.",
                );
            }
        },
    };
    if routes_prompt::abort_session(&target) {
        // 子 Agent 的流只认自己的 CancelToken：父回合停止时一并取消，
        // 否则界面看起来「主回合停了，子 Agent 还在输出」。
        crate::turn_host::cancel_children_of(&target);
        crate::node_peer::emit_hook(
            "interrupt",
            serde_json::json!({
                "hook": "interrupt",
                "sessionId": target,
                "reason": "user_abort",
                "source": "user",
            }),
        );
        success()
    } else {
        error(
            StatusCode::NOT_FOUND,
            "session_not_found",
            "That session is not running.",
        )
    }
}

// ---------------------------------------------------------------------------
// PUT /session/title（当前会话，`src/server/server.ts:2028`）
// ---------------------------------------------------------------------------

/// JS 的 `title.trim().slice(0, 100)`：按 UTF-16 码元截断。
///
/// 切在代理对中间时 Rust 表示不了孤立代理项，这里退回「不切半个字符」——与仓库里其它
/// UTF-16 截断处的取舍一致。
fn clip_title(title: &str) -> String {
    let trimmed = title.trim();
    let mut used = 0usize;
    let mut out = String::new();
    for ch in trimmed.chars() {
        let width = ch.len_utf16();
        if used + width > 100 {
            break;
        }
        used += width;
        out.push(ch);
    }
    out
}

/// `PUT /session/title { title }` → `200 { title }`。
///
/// Node 在这里走 `runtime.renameSession`：`trim().slice(0,100)`、空标题抛错、`appendTitle`、
/// 广播 `session_title`。Rust 侧没有内存 runtime，直接对 `state.json` 指向的当前会话文件操作。
pub async fn session_title(State(state): State<AppState>, body: Bytes) -> Response {
    let value: serde_json::Value = match serde_json::from_slice(&body) {
        Ok(value) => value,
        Err(_) => return invalid_request("Invalid JSON body."),
    };
    let title = clip_title(
        value
            .get("title")
            .and_then(|title| title.as_str())
            .unwrap_or(""),
    );
    let Some(path) = meow_store::history::current_session_file(state.inner.catalog.sessions_dir())
    else {
        return error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "No active session.",
        );
    };
    if title.is_empty() {
        return error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "Title must not be empty.",
        );
    }
    let mut store = match SessionStore::load(&path) {
        Ok(store) => store,
        Err(failure) => {
            return error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                failure.to_string(),
            );
        }
    };
    let session_id = store.id().unwrap_or_default();
    let appended = store.append_title(title.as_str());
    let flushed = if appended.is_ok() {
        store.flush()
    } else {
        Ok(())
    };
    let _ = store.close();
    if let Err(failure) = appended.and(flushed) {
        return error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            failure.to_string(),
        );
    }

    let event = meow_events::MeowEvent::new(meow_events::EventPayload::SessionTitle(
        meow_events::SessionTitle {
            session_id: session_id.clone(),
            title: title.clone(),
        },
    ));
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(&event.to_json_string()) {
        state.inner.events.publish(&value);
    }
    crate::node_peer::emit_hook(
        "session_info_changed",
        serde_json::json!({
            "hook": "session_info_changed",
            "sessionId": session_id,
            "title": title.as_str(),
        }),
    );

    let mut object = meow_session::json::JsObject::new();
    object.set("title", JsValue::string(title));
    match JsValue::Object(object).stringify() {
        Some(text) => json_text(StatusCode::OK, text),
        None => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "failed to serialize",
        ),
    }
}

// ---------------------------------------------------------------------------
// 第二批的共用件
// ---------------------------------------------------------------------------

/// `readJsonBody`：空 body 当 `{}`。
fn parse_body(body: &Bytes) -> Result<serde_json::Value, Response> {
    if body.is_empty() {
        return Ok(serde_json::Value::Object(Default::default()));
    }
    serde_json::from_slice(body).map_err(|_| invalid_request("Invalid JSON body."))
}

fn not_found_error(code: &str, message: impl Into<String>) -> Response {
    error(StatusCode::NOT_FOUND, code, message)
}

/// `String(value)`：只覆盖错误文案里真的会出现的几种。
fn js_to_text(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::Null => "null".to_owned(),
        serde_json::Value::Bool(flag) => flag.to_string(),
        serde_json::Value::Number(number) => {
            meow_learning::number_text(number.as_f64().unwrap_or(f64::NAN))
        }
        serde_json::Value::String(text) => text.clone(),
        serde_json::Value::Array(items) => items
            .iter()
            .map(|item| match item {
                serde_json::Value::Null => String::new(),
                other => js_to_text(other),
            })
            .collect::<Vec<_>>()
            .join(","),
        serde_json::Value::Object(_) => "[object Object]".to_owned(),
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

fn number_of(entry: &JsValue, key: &str) -> f64 {
    match entry.get(key) {
        Some(JsValue::Number(value)) => *value,
        _ => 0.0,
    }
}

/// `path.resolve` 的 `.` / `..` 归一化（不跟符号链接）。
fn normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(component);
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// `resolveSessionFile`：只接受 sessions 目录顶层的 `.jsonl`。
fn resolve_session_file(sessions_dir: &Path, input: Option<&serde_json::Value>) -> Option<PathBuf> {
    let raw = input?.as_str()?.trim();
    if raw.is_empty() {
        return None;
    }
    let resolved = match meow_store::js::resolve_path(raw) {
        Some(resolved) => PathBuf::from(resolved),
        None => PathBuf::from(raw),
    };
    let parent = normalize_path(resolved.parent()?);
    if parent != normalize_path(sessions_dir) {
        return None;
    }
    let name = resolved.file_name()?.to_str()?;
    name.ends_with(".jsonl").then_some(resolved)
}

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

/// Node 的 libuv 错误文案：`ENOENT: no such file or directory, open '<path>'`。
fn session_failure_message(path: &Path, failure: &meow_session::SessionError) -> String {
    match failure {
        meow_session::SessionError::Io { code, .. } => match *code {
            "ENOENT" => format!(
                "ENOENT: no such file or directory, open '{}'",
                path.to_string_lossy()
            ),
            "EACCES" | "EPERM" => format!(
                "EACCES: permission denied, open '{}'",
                path.to_string_lossy()
            ),
            "EISDIR" => format!(
                "EISDIR: illegal operation on a directory, open '{}'",
                path.to_string_lossy()
            ),
            _ => failure.to_string(),
        },
        other => other.to_string(),
    }
}

fn load_session(path: &Path) -> Result<SessionStore, String> {
    SessionStore::load(path).map_err(|failure| session_failure_message(path, &failure))
}

/// 当前会话的 cwd（`state.json` → 会话头）。
fn current_session_cwd(state: &AppState) -> Option<String> {
    let path = meow_store::history::current_session_file(state.inner.catalog.sessions_dir())?;
    let store = SessionStore::load(&path).ok()?;
    store
        .entries()
        .first()
        .and_then(|header| header.get("cwd"))
        .and_then(JsValue::as_string)
        .map(JsString::to_string_lossy)
}

/// `session.messages`：只留 `message` 条目，剥掉内联的图片 / 文档。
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

fn header_field<'a>(entries: &'a [JsValue], key: &str) -> Option<&'a JsValue> {
    entries.first().and_then(|header| header.get(key))
}

// ---------------------------------------------------------------------------
// POST /session/new
// ---------------------------------------------------------------------------

fn is_approval_mode(value: &serde_json::Value) -> bool {
    matches!(
        value.as_str(),
        Some("default" | "read-only" | "ask" | "auto" | "full")
    )
}

fn normalize_approval_mode(value: &str) -> &str {
    match value {
        "default" => "ask",
        "read-only" | "ask" | "auto" | "full" => value,
        _ => "auto",
    }
}

/// `MEOWCODE_WORKTREES_DIR ?? path.join(path.dirname(sessionsDir), "worktrees")`。
fn session_worktrees_dir(sessions_dir: &Path) -> PathBuf {
    if let Ok(value) = std::env::var("MEOWCODE_WORKTREES_DIR") {
        return PathBuf::from(value);
    }
    sessions_dir
        .parent()
        .map(|parent| parent.join("worktrees"))
        .unwrap_or_else(|| PathBuf::from("worktrees"))
}

/// `SessionWorktree` 的 JSON 形态：键序与 Node 对象字面量一致。
fn worktree_js(worktree: &meow_git::worktree::SessionWorktree) -> JsValue {
    let mut object = JsObject::new();
    object.set("sourceCwd", JsValue::from(worktree.source_cwd.clone()));
    object.set("repoRoot", JsValue::from(worktree.repo_root.clone()));
    object.set("path", JsValue::from(worktree.path.clone()));
    object.set("branch", JsValue::from(worktree.branch.clone()));
    object.set("baseSha", JsValue::from(worktree.base_sha.clone()));
    object.set("createdAt", JsValue::from(worktree.created_at.clone()));
    JsValue::Object(object)
}

/// Node `sendError` 的 `worktree_failed` 文案：`detail && detail !== message ? `${message}\n${detail}` : message`。
fn worktree_error_message(failure: &meow_git::GitError) -> String {
    match failure.detail.as_deref() {
        Some(detail) if detail != failure.message => format!("{}\n{detail}", failure.message),
        _ => failure.message.clone(),
    }
}

/// 会话文件创建失败时回滚刚建的 worktree（`removeSessionWorktree`，失败一律吞掉）。
fn rollback_worktree(created: meow_git::worktree::CreatedSessionWorktree) {
    meow_git::worktree::remove_session_worktree(&created.worktree);
}

/// `POST /session/new { cwd?, worktree?, approvalMode?, worktreeSettings? }`。
pub async fn session_new(State(state): State<AppState>, body: Bytes) -> Response {
    let value = match parse_body(&body) {
        Ok(value) => value,
        Err(response) => return response,
    };
    if let Some(mode) = value.get("approvalMode").filter(|mode| !mode.is_null()) {
        if !is_approval_mode(mode) {
            return invalid_request(format!(
                "approvalMode must be \"read-only\", \"ask\", \"auto\", or \"full\", got {}",
                js_to_text(mode)
            ));
        }
    }
    let cwd = match value.get("cwd") {
        Some(serde_json::Value::String(text)) => match meow_store::js::resolve_path(text) {
            Some(resolved) => resolved,
            None => return invalid_request("cwd must be a path."),
        },
        Some(serde_json::Value::Null) | None => current_session_cwd(&state)
            .unwrap_or_else(|| state.inner.workspace.to_string_lossy().into_owned()),
        Some(_) => return invalid_request("cwd must be a path."),
    };
    let sessions_dir = state.inner.catalog.sessions_dir().to_path_buf();
    let mut created_worktree: Option<meow_git::worktree::CreatedSessionWorktree> = None;
    let cwd = if value.get("worktree") == Some(&serde_json::Value::Bool(true)) {
        let settings = value.get("worktreeSettings");
        let setting = |key: &str| {
            settings
                .and_then(|settings| settings.get(key))
                .and_then(serde_json::Value::as_bool)
                == Some(true)
        };
        let auto_cleanup = setting("autoCleanup");
        let fetch_upstream = setting("fetchUpstream");
        let requested_max_keep = settings
            .and_then(|settings| settings.get("maxKeep"))
            .and_then(serde_json::Value::as_f64)
            .filter(|value| value.is_finite())
            .unwrap_or(15.0);
        // `Math.max(1, Math.min(100, Math.floor(requestedMaxKeep)))`
        let max_keep = requested_max_keep.floor().clamp(1.0, 100.0) as i64;
        let worktrees_dir = session_worktrees_dir(&sessions_dir);
        let catalog = state.inner.catalog.clone();
        let source_cwd = cwd.clone();
        let outcome = tokio::task::spawn_blocking(
            move || -> Result<meow_git::worktree::CreatedSessionWorktree, meow_git::GitError> {
                if auto_cleanup {
                    let referenced: Vec<String> = catalog
                        .list_sessions()
                        .into_iter()
                        .filter_map(|session| session.worktree.map(|worktree| worktree.path))
                        .collect();
                    let dir_text = worktrees_dir.to_string_lossy().into_owned();
                    let cleanup = meow_git::worktree::prune_session_worktrees(
                        meow_git::worktree::PruneWorktreesOptions {
                            worktrees_dir: &dir_text,
                            max_keep,
                            referenced_paths: &referenced,
                        },
                    );
                    if cleanup.removed > 0 || cleanup.failed > 0 {
                        eprintln!(
                            "[worktree] cleanup removed={} skippedDirty={} skippedReferenced={} failed={}",
                            cleanup.removed,
                            cleanup.skipped_dirty,
                            cleanup.skipped_referenced,
                            cleanup.failed
                        );
                    }
                }
                meow_git::worktree::create_session_worktree(
                    &source_cwd,
                    &worktrees_dir.to_string_lossy(),
                    meow_git::worktree::CreateWorktreeOptions { fetch_upstream },
                )
            },
        )
        .await;
        let created = match outcome {
            Ok(Ok(created)) => created,
            Ok(Err(failure)) => {
                return error(
                    StatusCode::BAD_REQUEST,
                    "worktree_failed",
                    worktree_error_message(&failure),
                );
            }
            Err(join_error) => {
                return error(
                    StatusCode::BAD_REQUEST,
                    "worktree_failed",
                    join_error.to_string(),
                );
            }
        };
        let session_cwd = created.cwd.clone();
        created_worktree = Some(created);
        session_cwd
    } else {
        cwd
    };
    let create_options = CreateOptions {
        worktree: created_worktree
            .as_ref()
            .map(|created| worktree_js(&created.worktree)),
        ..CreateOptions::default()
    };
    let mut file_path = sessions_dir.join(session_file_name(&cwd, &file_stamp()));
    let mut ids = meow_session::RandomIds::default();
    let mut created = None;
    for attempt in 0..4 {
        match SessionStore::create(&file_path, &cwd, &create_options) {
            Ok(store) => {
                created = Some(store);
                break;
            }
            Err(meow_session::SessionError::Io { code: "EEXIST", .. }) if attempt < 3 => {
                let uuid = ids.next_uuid();
                let suffix: String = uuid.chars().filter(|unit| *unit != '-').take(8).collect();
                let name = file_path
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let base = name.strip_suffix(".jsonl").unwrap_or(&name).to_owned();
                file_path = sessions_dir.join(format!("{base}_{suffix}.jsonl"));
            }
            Err(failure) => {
                if let Some(worktree) = created_worktree.take() {
                    rollback_worktree(worktree);
                }
                return invalid_request(session_failure_message(&file_path, &failure));
            }
        }
    }
    let Some(mut store) = created else {
        if let Some(worktree) = created_worktree.take() {
            rollback_worktree(worktree);
        }
        return invalid_request("Failed to create the session file.");
    };
    let id = store.id().unwrap_or_default();
    if let Some(mode) = value
        .get("approvalMode")
        .and_then(|mode| mode.as_str())
        .filter(|mode| !mode.is_empty())
    {
        let mut settings = JsObject::new();
        settings.set("approvalMode", JsValue::from(normalize_approval_mode(mode)));
        let _ = store.append_session_settings(&JsValue::Object(settings));
        let _ = store.flush();
    }
    let _ = store.close();

    let state_store =
        meow_store::session_state::SessionStateStore::new(state.inner.catalog.sessions_dir());
    if let Err(failure) = state_store.remember_active_session(&file_path) {
        return error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            failure.to_string(),
        );
    }
    crate::node_peer::emit_session_start(&id, &cwd);

    let mut object = JsObject::new();
    object.set("id", JsValue::from(id));
    object.set("cwd", JsValue::from(cwd));
    object.set(
        "filePath",
        JsValue::from(file_path.to_string_lossy().into_owned()),
    );
    object.set("messages", JsValue::Array(Vec::new()));
    if let Some(created) = &created_worktree {
        object.set("worktree", worktree_js(&created.worktree));
        if created.dirty {
            object.set("worktreeDirty", JsValue::Bool(true));
        }
    }
    match JsValue::Object(object).stringify() {
        Some(text) => json_text(StatusCode::OK, text),
        None => invalid_request("failed to serialize"),
    }
}

// ---------------------------------------------------------------------------
// POST /session/switch
// ---------------------------------------------------------------------------

/// `POST /session/switch { filePath }` → `{ id, cwd, worktree, filePath, messages }`。
pub async fn session_switch(State(state): State<AppState>, body: Bytes) -> Response {
    let value = match parse_body(&body) {
        Ok(value) => value,
        Err(response) => return response,
    };
    let sessions_dir = state.inner.catalog.sessions_dir().to_path_buf();
    let Some(file_path) = resolve_session_file(&sessions_dir, value.get("filePath")) else {
        return invalid_request("filePath must be a session file.");
    };
    let mut store = match load_session(&file_path) {
        Ok(store) => store,
        Err(message) => return invalid_request(message),
    };
    let entries = store.entries().to_vec();
    let id = store.id().unwrap_or_default();
    let cwd = text_of(header_field(&entries, "cwd")).unwrap_or_default();
    let worktree = header_field(&entries, "worktree")
        .filter(|value| value.is_truthy())
        .cloned()
        .unwrap_or(JsValue::Null);
    let messages = projected_messages(&entries);
    let _ = store.close();

    let state_store =
        meow_store::session_state::SessionStateStore::new(state.inner.catalog.sessions_dir());
    if let Some(previous_path) = meow_store::history::current_session_file(&sessions_dir)
        && previous_path != file_path
    {
        if let Ok(mut previous_store) = SessionStore::load(&previous_path) {
            let previous_id = previous_store.id().unwrap_or_default();
            let previous_cwd =
                text_of(header_field(previous_store.entries(), "cwd")).unwrap_or_default();
            let _ = previous_store.close();
            if !previous_id.is_empty() {
                crate::node_peer::emit_session_end(&previous_id, &previous_cwd, "switch");
            }
        }
    }
    if let Err(failure) = state_store.remember_active_session(&file_path) {
        return error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            failure.to_string(),
        );
    }
    crate::node_peer::emit_session_start(&id, &cwd);

    let mut object = JsObject::new();
    object.set("id", JsValue::from(id));
    object.set("cwd", JsValue::from(cwd));
    object.set("worktree", worktree);
    object.set(
        "filePath",
        JsValue::from(file_path.to_string_lossy().into_owned()),
    );
    object.set("messages", messages);
    match JsValue::Object(object).stringify() {
        Some(text) => json_text(StatusCode::OK, text),
        None => invalid_request("failed to serialize"),
    }
}

// ---------------------------------------------------------------------------
// PUT /sessions/title
// ---------------------------------------------------------------------------

/// `PUT /sessions/title { filePath, title }` → `{ title }`（任意会话，不必是当前会话）。
pub async fn sessions_title(State(state): State<AppState>, body: Bytes) -> Response {
    let value = match parse_body(&body) {
        Ok(value) => value,
        Err(response) => return response,
    };
    let sessions_dir = state.inner.catalog.sessions_dir().to_path_buf();
    let Some(file_path) = resolve_session_file(&sessions_dir, value.get("filePath")) else {
        return invalid_request("filePath must be a session file.");
    };
    let title = clip_title(&value.get("title").map(js_to_text).unwrap_or_default());
    if title.is_empty() {
        return invalid_request("title must be a non-empty string.");
    }
    let mut store = match load_session(&file_path) {
        Ok(store) => store,
        Err(message) => return not_found_error("rename_failed", message),
    };
    let session_id = store.id().unwrap_or_default();
    let appended = store.append_title(title.as_str());
    let flushed = if appended.is_ok() {
        store.flush()
    } else {
        Ok(())
    };
    let _ = store.close();
    if let Err(failure) = appended.and(flushed) {
        return not_found_error(
            "rename_failed",
            session_failure_message(&file_path, &failure),
        );
    }

    let event = meow_events::MeowEvent::new(meow_events::EventPayload::SessionTitle(
        meow_events::SessionTitle {
            session_id: session_id.clone(),
            title: title.clone(),
        },
    ));
    if let Ok(event_value) = serde_json::from_str::<serde_json::Value>(&event.to_json_string()) {
        state.inner.events.publish(&event_value);
    }
    crate::node_peer::emit_hook(
        "session_info_changed",
        serde_json::json!({
            "hook": "session_info_changed",
            "sessionId": session_id,
            "title": title.as_str(),
        }),
    );

    let mut object = JsObject::new();
    object.set("title", JsValue::string(title));
    match JsValue::Object(object).stringify() {
        Some(text) => json_text(StatusCode::OK, text),
        None => invalid_request("failed to serialize"),
    }
}

// ---------------------------------------------------------------------------
// POST /session/answer
// ---------------------------------------------------------------------------

/// `POST /session/answer { callId, answers?, answer? }`。
///
/// 回合里的 `ask_user` 会登记在 [`crate::ask_broker`]，这里按 `callId` 送达答案；
/// 找不到登记（已回答过 / 回合已结束）就回 `handled: false`——与 Node 的 `respondToAsk` 一致。
pub async fn session_answer(body: Bytes) -> Response {
    let value = match parse_body(&body) {
        Ok(value) => value,
        Err(response) => return response,
    };
    let Some(call_id) = value
        .get("callId")
        .and_then(|call| call.as_str())
        .map(str::trim)
        .filter(|call| !call.is_empty())
    else {
        return invalid_request("callId is required");
    };
    // `Array.isArray(body.answers) ? body.answers.map(answerText) : [answerText(body.answer)]`
    let answers = match value.get("answers") {
        Some(serde_json::Value::Array(items)) => items
            .iter()
            .map(crate::ask_broker::answer_text)
            .collect::<Vec<_>>(),
        _ => vec![crate::ask_broker::answer_text(
            value.get("answer").unwrap_or(&serde_json::Value::Null),
        )],
    };
    let handled = crate::ask_broker::shared().resolve(call_id, answers);
    let mut object = JsObject::new();
    object.set("success", JsValue::Bool(true));
    object.set("handled", JsValue::Bool(handled));
    match JsValue::Object(object).stringify() {
        Some(text) => json_text(StatusCode::OK, text),
        None => invalid_request("failed to serialize"),
    }
}

// ---------------------------------------------------------------------------
// queue/remove · queue/reorder · queue/edit
// ---------------------------------------------------------------------------

/// `invalidSessionId(value)` + `resolveRuntime`：`sessionId` 指定时必须是在跑的会话。
fn queue_target_missing(state: &AppState, body: &serde_json::Value) -> Option<Response> {
    let session_id = match body.get("sessionId") {
        None => return None,
        Some(serde_json::Value::String(text)) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                return Some(invalid_request("sessionId must be a non-empty string"));
            }
            trimmed.to_owned()
        }
        Some(_) => return Some(invalid_request("sessionId must be a non-empty string")),
    };
    if current_session_id(state).as_deref() == Some(session_id.as_str()) {
        None
    } else {
        Some(not_found_error(
            "session_not_found",
            "That session is not running.",
        ))
    }
}

fn required_id(body: &serde_json::Value) -> Result<String, Response> {
    // Node 只用 `trim()` 判空，随后把原始 id 交给队列查找（带空白的 id 找不到 → 404）。
    match body.get("id") {
        Some(serde_json::Value::String(text)) if !text.trim().is_empty() => Ok(text.clone()),
        _ => Err(invalid_request("id must be a non-empty string")),
    }
}

fn not_queued() -> Response {
    not_found_error("not_queued", "Queued prompt not found.")
}

/// `POST /session/queue/remove { id, sessionId? }`。
pub async fn queue_remove(State(state): State<AppState>, body: Bytes) -> Response {
    let value = match parse_body(&body) {
        Ok(value) => value,
        Err(response) => return response,
    };
    if let Err(response) = required_id(&value) {
        return response;
    }
    if let Some(response) = queue_target_missing(&state, &value) {
        return response;
    }
    let Some(queue) = resolve_queue(&state, &value).await else {
        return not_queued();
    };
    if !queue.remove(&required_id(&value).expect("id was validated")) {
        return not_queued();
    }
    json_response(StatusCode::OK, &serde_json::json!({ "removed": true }))
}

/// `POST /session/queue/reorder { id, beforeId?, sessionId? }`。
pub async fn queue_reorder(State(state): State<AppState>, body: Bytes) -> Response {
    let value = match parse_body(&body) {
        Ok(value) => value,
        Err(response) => return response,
    };
    if let Err(response) = required_id(&value) {
        return response;
    }
    if let Some(before) = value.get("beforeId") {
        let valid = before.is_null()
            || matches!(before, serde_json::Value::String(text) if !text.trim().is_empty());
        if !valid {
            return invalid_request("beforeId must be a string or null");
        }
    }
    if let Some(response) = queue_target_missing(&state, &value) {
        return response;
    }
    let Some(queue) = resolve_queue(&state, &value).await else {
        return not_queued();
    };
    // `beforeId` 缺省与 `null` 都是队尾；与 Node 一样按原字符串匹配锚点。
    let before_id = value.get("beforeId").and_then(serde_json::Value::as_str);
    let id = required_id(&value).expect("id was validated");
    if !queue.reorder(&id, before_id) {
        return not_queued();
    }
    json_response(
        StatusCode::OK,
        &serde_json::json!({ "reordered": true, "queuedPrompts": queued_prompts(&queue) }),
    )
}

/// `POST /session/queue/edit { id, message, sessionId? }`。
pub async fn queue_edit(State(state): State<AppState>, body: Bytes) -> Response {
    let value = match parse_body(&body) {
        Ok(value) => value,
        Err(response) => return response,
    };
    if let Err(response) = required_id(&value) {
        return response;
    }
    let message = value
        .get("message")
        .and_then(|message| message.as_str())
        .filter(|message| !message.trim().is_empty());
    let Some(message) = message else {
        return invalid_request("message must be a non-empty string");
    };
    if let Some(response) = queue_target_missing(&state, &value) {
        return response;
    }
    let Some(queue) = resolve_queue(&state, &value).await else {
        return not_queued();
    };
    let id = required_id(&value).expect("id was validated");
    if !queue.edit(&id, message) {
        return not_queued();
    }
    json_response(
        StatusCode::OK,
        &serde_json::json!({ "edited": true, "queuedPrompts": queued_prompts(&queue) }),
    )
}

/// 校验通过后找到这条会话的排队状态：会话解析不出来，或本进程里它还没有排队状态 → `None`。
async fn resolve_queue(
    state: &AppState,
    body: &serde_json::Value,
) -> Option<std::sync::Arc<routes_prompt::SessionQueue>> {
    let session_id = body
        .get("sessionId")
        .and_then(serde_json::Value::as_str)
        .map(str::trim);
    let path = routes_prompt::resolve_session(state, session_id)
        .await
        .ok()?;
    routes_prompt::session_queue(&path)
}

/// `target.queuedPrompts`：`[{ id, text }]`。
fn queued_prompts(queue: &routes_prompt::SessionQueue) -> serde_json::Value {
    serde_json::Value::Array(
        queue
            .snapshots()
            .into_iter()
            .map(|item| serde_json::json!({ "id": item.id, "text": item.text }))
            .collect(),
    )
}

// ---------------------------------------------------------------------------
// /session/steer 与 /session/recovered/discard
// ---------------------------------------------------------------------------

/// `recoveredQueue` getter（`session-store.ts:504`）：未被移除、也未被 `turn_start`
/// 交付的排队消息。与 `routes_side` 的同名投影同一口径。
pub(crate) fn recovered_queue(entries: &[JsValue]) -> Vec<JsValue> {
    let removed: Vec<&JsValue> = entries
        .iter()
        .filter(|entry| entry_kind(entry).as_deref() == Some("queued_prompt_removed"))
        .filter_map(|entry| entry.get("queueId"))
        .collect();
    let delivered: Vec<&JsValue> = entries
        .iter()
        .filter(|entry| entry_kind(entry).as_deref() == Some("turn_start"))
        .filter_map(|entry| entry.get("queueId"))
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

/// `POST /session/steer { id, sessionId? }`（`server.ts:3318`）。
///
/// Node 的语义：id 必须是非空字符串；传了 `sessionId` 时必须指向当前 / 后台 runtime，
/// 否则 404；然后 `steerQueuedPrompt` 在内存队列里找 id，找不到抛
/// `Queued prompt not found.` → 409 `not_steerable`。
///
/// Rust 的排队项在进程内 `SessionQueue` 里：命中且会话有回合在跑时把该项移到队首并中止
/// 当前回合（与侧栏 steer 同口径，回合线程看到 `steer_pending` 后保留队列从队首继续）；
/// 找不到 / 没有活动回合时仍是 409。`sessionId` 不指向当前会话 → 404。
pub async fn session_steer(State(state): State<AppState>, body: Bytes) -> Response {
    let value = match parse_body(&body) {
        Ok(value) => value,
        Err(response) => return response,
    };
    let id = match required_id(&value) {
        Ok(id) => id,
        Err(response) => return response,
    };
    let session_id = match value.get("sessionId") {
        None => None,
        Some(serde_json::Value::String(text)) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                return invalid_request("sessionId must be a non-empty string");
            }
            Some(trimmed.to_owned())
        }
        Some(_) => return invalid_request("sessionId must be a non-empty string"),
    };
    if let Some(session_id) = session_id {
        if current_session_id(&state).as_deref() != Some(session_id.as_str()) {
            return not_found_error("session_not_found", "That session is not running.");
        }
    }
    let Some(path) = meow_store::history::current_session_file(state.inner.catalog.sessions_dir())
    else {
        return error(
            StatusCode::CONFLICT,
            "not_steerable",
            "Queued prompt not found.",
        );
    };
    let Some(queue) = routes_prompt::session_queue(&path) else {
        return error(
            StatusCode::CONFLICT,
            "not_steerable",
            "Queued prompt not found.",
        );
    };
    let session_id = current_session_id(&state);
    match queue.steer(&id, || {
        // 插话 = 中止当前回合、把这条移到队首立刻执行；子 Agent 一并中止。
        if let Some(session_id) = session_id.as_deref() {
            routes_prompt::abort_session(session_id);
            crate::turn_host::cancel_children_of(session_id);
        }
    }) {
        Ok(_) => {
            if let Some(session_id) = session_id.as_deref() {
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
            success()
        }
        Err(message) => error(StatusCode::CONFLICT, "not_steerable", message),
    }
}

/// `POST /session/recovered/discard { id }`（`server.ts:3303`）。
///
/// 丢弃重启后恢复出来的待发送消息：在 `state.json` 指向的会话文件里确认该 id 仍在
/// `recoveredQueue`，再追加一条 `queued_prompt_removed`（`reason: "discarded"`）并 flush。
pub async fn session_recovered_discard(State(state): State<AppState>, body: Bytes) -> Response {
    let value = match parse_body(&body) {
        Ok(value) => value,
        Err(response) => return response,
    };
    // Node 只用 `trim()` 判空，随后把**未裁剪**的 id 交给 `discardRecoveredPrompt` 比对。
    let Some(id) = value.get("id").and_then(serde_json::Value::as_str) else {
        return invalid_request("id must be a non-empty string");
    };
    if id.trim().is_empty() {
        return invalid_request("id must be a non-empty string");
    }
    let id = id.to_owned();
    let not_recovered = || not_found_error("not_recovered", "Recovered prompt not found.");
    let Some(path) = meow_store::history::current_session_file(state.inner.catalog.sessions_dir())
    else {
        return not_recovered();
    };
    let mut store = match SessionStore::load(&path) {
        Ok(store) => store,
        Err(_) => return not_recovered(),
    };
    let found = recovered_queue(store.entries()).iter().any(|item| {
        item.get("id")
            .and_then(JsValue::as_string)
            .is_some_and(|item_id| item_id.to_string_lossy() == id)
    });
    if !found {
        return not_recovered();
    }
    if let Err(failure) = store.append_queued_prompt_removed(id.as_str(), "discarded") {
        return error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            failure.to_string(),
        );
    }
    if let Err(failure) = store.flush() {
        return error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            failure.to_string(),
        );
    }
    let _ = store.close();
    let mut object = JsObject::new();
    object.set("discarded", JsValue::Bool(true));
    match JsValue::Object(object).stringify() {
        Some(text) => json_text(StatusCode::OK, text),
        None => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "failed to serialize",
        ),
    }
}

// ---------------------------------------------------------------------------
// /session/export：ExportDoc（`src/agent/session-export.ts`）
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default)]
struct ExportUsage {
    input_tokens: f64,
    output_tokens: f64,
    cache_read_tokens: f64,
    cache_write_tokens: f64,
}

impl ExportUsage {
    fn add(&mut self, entry: &JsValue) {
        self.input_tokens += number_of(entry, "inputTokens");
        self.output_tokens += number_of(entry, "outputTokens");
        self.cache_read_tokens += number_of(entry, "cacheReadTokens");
        self.cache_write_tokens += number_of(entry, "cacheWriteTokens");
    }

    fn to_js(&self) -> JsValue {
        let mut object = JsObject::new();
        object.set("inputTokens", JsValue::number(self.input_tokens));
        object.set("outputTokens", JsValue::number(self.output_tokens));
        object.set("cacheReadTokens", JsValue::number(self.cache_read_tokens));
        object.set("cacheWriteTokens", JsValue::number(self.cache_write_tokens));
        JsValue::Object(object)
    }
}

#[derive(Clone, Debug)]
struct ExportToolCall {
    call_id: String,
    tool: String,
    input: JsValue,
    output: Option<String>,
    ok: Option<bool>,
}

impl ExportToolCall {
    fn to_js(&self) -> JsValue {
        let mut object = JsObject::new();
        object.set("callId", JsValue::from(self.call_id.clone()));
        object.set("tool", JsValue::from(self.tool.clone()));
        object.set("input", self.input.clone());
        if let Some(output) = &self.output {
            object.set("output", JsValue::from(output.clone()));
        }
        if let Some(ok) = self.ok {
            object.set("ok", JsValue::Bool(ok));
        }
        JsValue::Object(object)
    }
}

#[derive(Clone, Debug)]
enum ExportItem {
    User {
        at: Option<String>,
        text: JsValue,
        images: Vec<JsValue>,
        documents: Vec<JsValue>,
    },
    Assistant {
        at: Option<String>,
        text: JsValue,
        thinking: Option<String>,
        calls: Vec<usize>,
    },
    Tool {
        at: Option<String>,
        call: usize,
    },
    Approval {
        at: Option<String>,
        call_id: String,
        tool: String,
        approved: bool,
        reason: Option<String>,
    },
}

#[derive(Clone, Debug, Default)]
struct ExportTurn {
    index: f64,
    turn_id: Option<String>,
    started_at: Option<String>,
    items: Vec<ExportItem>,
    usage: Option<ExportUsage>,
    status: Option<String>,
    error: Option<String>,
    ended_at: Option<String>,
}

#[derive(Clone, Debug, Default)]
struct ExportSession {
    id: String,
    title: String,
    cwd: String,
    created_at: String,
    message_count: f64,
    parent_session_id: Option<String>,
    root_session_id: Option<String>,
    worktree: Option<JsValue>,
    provider_id: Option<String>,
    model: Option<String>,
}

impl ExportSession {
    fn to_js(&self) -> JsValue {
        let mut object = JsObject::new();
        object.set("id", JsValue::from(self.id.clone()));
        object.set("title", JsValue::from(self.title.clone()));
        object.set("cwd", JsValue::from(self.cwd.clone()));
        object.set("createdAt", JsValue::from(self.created_at.clone()));
        object.set("messageCount", JsValue::number(self.message_count));
        if let Some(value) = &self.parent_session_id {
            object.set("parentSessionId", JsValue::from(value.clone()));
        }
        if let Some(value) = &self.root_session_id {
            object.set("rootSessionId", JsValue::from(value.clone()));
        }
        if let Some(value) = &self.worktree {
            object.set("worktree", value.clone());
        }
        if let Some(value) = &self.provider_id {
            object.set("providerId", JsValue::from(value.clone()));
        }
        if let Some(value) = &self.model {
            object.set("model", JsValue::from(value.clone()));
        }
        JsValue::Object(object)
    }
}

#[derive(Clone, Debug)]
struct ExportCompaction {
    message_index: f64,
    summary: String,
    status: Option<String>,
}

#[derive(Clone, Debug, Default)]
struct ExportDoc {
    session: ExportSession,
    turns: Vec<ExportTurn>,
    loose: Option<ExportTurn>,
    compactions: Vec<ExportCompaction>,
    checkpoints: Vec<JsValue>,
    usage: ExportUsage,
    calls: Vec<ExportToolCall>,
}

fn parse_arguments(raw: &str) -> JsValue {
    match JsValue::parse(raw) {
        Ok(value) => value,
        Err(_) => JsValue::from(raw),
    }
}

/// `toImages(entry.message.images, entry.imageRefs)`。
fn to_images(images: Option<&JsValue>, refs: Option<&JsValue>) -> Vec<JsValue> {
    let data_list = images.and_then(JsValue::as_array).unwrap_or(&[]);
    let ref_list = refs.and_then(JsValue::as_array).unwrap_or(&[]);
    let mut out = Vec::new();
    for index in 0..data_list.len().max(ref_list.len()) {
        let data = data_list.get(index);
        let reference = ref_list.get(index);
        let mime = data
            .and_then(|item| text_of(item.get("mimeType")))
            .or_else(|| reference.and_then(|item| text_of(item.get("mimeType"))));
        let Some(mime) = mime else { continue };
        let mut object = JsObject::new();
        object.set("mimeType", JsValue::from(mime));
        if let Some(text) = data
            .and_then(|item| text_of(item.get("data")))
            .filter(|text| !text.is_empty())
        {
            object.set("data", JsValue::from(text));
        }
        if let Some(text) = reference
            .and_then(|item| text_of(item.get("file")))
            .filter(|text| !text.is_empty())
        {
            object.set("file", JsValue::from(text));
        }
        out.push(JsValue::Object(object));
    }
    out
}

/// `toDocuments(entry.message.documents, entry.documentRefs)`。
fn to_documents(documents: Option<&JsValue>, refs: Option<&JsValue>) -> Vec<JsValue> {
    let mut out = Vec::new();
    for document in documents.and_then(JsValue::as_array).unwrap_or(&[]) {
        let mut object = JsObject::new();
        if let Some(value) = document.get("mimeType") {
            object.set("mimeType", value.clone());
        }
        if let Some(value) = document.get("data") {
            object.set("data", value.clone());
        }
        if let Some(value) = document.get("name") {
            object.set("name", value.clone());
        }
        out.push(JsValue::Object(object));
    }
    if out.is_empty() {
        for reference in refs.and_then(JsValue::as_array).unwrap_or(&[]) {
            let mut object = JsObject::new();
            if let Some(value) = reference.get("mimeType") {
                object.set("mimeType", value.clone());
            }
            if let Some(value) = reference.get("file") {
                object.set("file", value.clone());
            }
            if let Some(value) = reference.get("name").filter(|value| value.is_truthy()) {
                object.set("name", value.clone());
            }
            out.push(JsValue::Object(object));
        }
    }
    out
}

fn turn_at<'a>(
    turns: &'a mut [ExportTurn],
    loose: &'a mut Option<ExportTurn>,
    current: Option<usize>,
) -> &'a mut ExportTurn {
    match current {
        Some(index) => &mut turns[index],
        None => loose.get_or_insert_with(|| ExportTurn {
            index: 0.0,
            ..ExportTurn::default()
        }),
    }
}

/// `buildExportDoc(entries, options)`。
fn build_export_doc(entries: &[JsValue], include_thinking: bool, include_tools: bool) -> ExportDoc {
    let mut doc = ExportDoc::default();
    let mut current: Option<usize> = None;
    let mut message_index = 0.0_f64;
    let mut pending: HashMap<String, usize> = HashMap::new();

    for entry in entries {
        match entry_kind(entry).as_deref() {
            Some("session") => {
                doc.session.id = text_of(entry.get("id")).unwrap_or_default();
                doc.session.cwd = text_of(entry.get("cwd")).unwrap_or_default();
                doc.session.created_at = text_of(entry.get("createdAt")).unwrap_or_default();
                doc.session.parent_session_id =
                    text_of(entry.get("parentSessionId")).filter(|value| !value.is_empty());
                doc.session.root_session_id =
                    text_of(entry.get("rootSessionId")).filter(|value| !value.is_empty());
                doc.session.worktree = entry
                    .get("worktree")
                    .filter(|value| value.is_truthy())
                    .cloned();
            }
            Some("title") => {
                doc.session.title = text_of(entry.get("title")).unwrap_or_default();
            }
            Some("turn_start") => {
                let mut turn = ExportTurn {
                    index: (doc.turns.len() + 1) as f64,
                    turn_id: text_of(entry.get("turnId")).filter(|value| !value.is_empty()),
                    started_at: text_of(entry.get("timestamp")),
                    ..ExportTurn::default()
                };
                turn.items = Vec::new();
                if let Some(provider) =
                    text_of(entry.get("providerId")).filter(|value| !value.is_empty())
                {
                    doc.session.provider_id = Some(provider);
                }
                if let Some(model) = text_of(entry.get("model")).filter(|value| !value.is_empty()) {
                    doc.session.model = Some(model);
                }
                doc.turns.push(turn);
                current = Some(doc.turns.len() - 1);
            }
            Some("turn_end") => {
                if let Some(index) = current {
                    let turn = &mut doc.turns[index];
                    turn.status = text_of(entry.get("status"));
                    turn.error = text_of(entry.get("error")).filter(|value| !value.is_empty());
                    turn.ended_at = text_of(entry.get("timestamp"));
                    current = None;
                }
            }
            Some("message") => {
                let Some(message) = entry.get("message") else {
                    continue;
                };
                message_index += 1.0;
                let role = text_of(message.get("role")).unwrap_or_default();
                let at = text_of(entry.get("timestamp"));
                if role == "user" {
                    doc.session.message_count += 1.0;
                    let images = to_images(message.get("images"), entry.get("imageRefs"));
                    let documents =
                        to_documents(message.get("documents"), entry.get("documentRefs"));
                    let text = message
                        .get("content")
                        .filter(|value| !is_nullish(value))
                        .cloned()
                        .unwrap_or(JsValue::Undefined);
                    turn_at(&mut doc.turns, &mut doc.loose, current)
                        .items
                        .push(ExportItem::User {
                            at,
                            text,
                            images,
                            documents,
                        });
                    continue;
                }
                if role == "assistant" {
                    doc.session.message_count += 1.0;
                    let mut calls = Vec::new();
                    if include_tools {
                        for call in message
                            .get("tool_calls")
                            .and_then(JsValue::as_array)
                            .unwrap_or(&[])
                        {
                            let call_id = text_of(call.get("id")).unwrap_or_default();
                            let function = call.get("function");
                            let tool = function
                                .and_then(|function| text_of(function.get("name")))
                                .unwrap_or_default();
                            let input = function
                                .and_then(|function| text_of(function.get("arguments")))
                                .map(|raw| parse_arguments(&raw))
                                .unwrap_or(JsValue::Undefined);
                            doc.calls.push(ExportToolCall {
                                call_id: call_id.clone(),
                                tool,
                                input,
                                output: None,
                                ok: None,
                            });
                            let index = doc.calls.len() - 1;
                            pending.insert(call_id, index);
                            calls.push(index);
                        }
                    }
                    let text = message
                        .get("content")
                        .filter(|value| !is_nullish(value))
                        .cloned()
                        .unwrap_or_else(|| JsValue::from(""));
                    let thinking = if include_thinking {
                        text_of(message.get("reasoning")).filter(|value| !value.is_empty())
                    } else {
                        None
                    };
                    let item = ExportItem::Assistant {
                        at,
                        text,
                        thinking,
                        calls,
                    };
                    turn_at(&mut doc.turns, &mut doc.loose, current)
                        .items
                        .push(item);
                    continue;
                }
                if role == "tool" {
                    let call_id = text_of(message.get("tool_call_id")).unwrap_or_default();
                    let index = match pending.get(&call_id) {
                        Some(index) => *index,
                        None => {
                            doc.calls.push(ExportToolCall {
                                call_id: call_id.clone(),
                                tool: text_of(message.get("name"))
                                    .unwrap_or_else(|| "tool".to_owned()),
                                input: JsValue::Object(JsObject::new()),
                                output: None,
                                ok: None,
                            });
                            doc.calls.len() - 1
                        }
                    };
                    doc.calls[index].output = text_of(message.get("content"));
                    doc.calls[index].ok = Some(true);
                    if include_tools {
                        turn_at(&mut doc.turns, &mut doc.loose, current)
                            .items
                            .push(ExportItem::Tool { at, call: index });
                    }
                }
            }
            Some("approval") => {
                let item = ExportItem::Approval {
                    at: text_of(entry.get("timestamp")),
                    call_id: text_of(entry.get("callId")).unwrap_or_default(),
                    tool: text_of(entry.get("tool")).unwrap_or_default(),
                    approved: matches!(entry.get("approved"), Some(JsValue::Bool(true))),
                    reason: text_of(entry.get("reason")).filter(|value| !value.is_empty()),
                };
                turn_at(&mut doc.turns, &mut doc.loose, current)
                    .items
                    .push(item);
            }
            Some("compaction_summary" | "native_compaction") => {
                doc.compactions.push(ExportCompaction {
                    message_index,
                    summary: text_of(entry.get("summary")).unwrap_or_default(),
                    status: None,
                });
            }
            Some("compaction_end") => {
                if let Some(last) = doc.compactions.last_mut() {
                    last.status = text_of(entry.get("status"));
                }
            }
            Some("checkpoint") => {
                let mut object = JsObject::new();
                if let Some(value) = entry.get("id") {
                    object.set("id", value.clone());
                }
                if let Some(label) = text_of(entry.get("label")).filter(|value| !value.is_empty()) {
                    object.set("label", JsValue::from(label));
                }
                if let Some(value) = entry.get("auto") {
                    object.set("auto", value.clone());
                }
                if let Some(value) = entry.get("timestamp") {
                    object.set("timestamp", value.clone());
                }
                if let Some(value) = entry.get("fileChanges") {
                    object.set("fileChanges", value.clone());
                }
                doc.checkpoints.push(JsValue::Object(object));
            }
            Some("usage") => {
                doc.usage.add(entry);
                if let Some(index) = current {
                    let usage = doc.turns[index]
                        .usage
                        .get_or_insert_with(ExportUsage::default);
                    usage.add(entry);
                }
            }
            _ => {}
        }
    }

    doc
}

fn is_nullish(value: &JsValue) -> bool {
    matches!(value, JsValue::Null | JsValue::Undefined)
}

fn set_optional(object: &mut JsObject, key: &str, value: &Option<String>) {
    if let Some(text) = value {
        object.set(key, JsValue::from(text.clone()));
    }
}

impl ExportTurn {
    fn to_js(&self, calls: &[ExportToolCall]) -> JsValue {
        let mut object = JsObject::new();
        object.set("index", JsValue::number(self.index));
        set_optional(&mut object, "turnId", &self.turn_id);
        set_optional(&mut object, "startedAt", &self.started_at);
        let items = self
            .items
            .iter()
            .map(|item| item.to_js(calls))
            .collect::<Vec<_>>();
        object.set("items", JsValue::Array(items));
        if let Some(usage) = &self.usage {
            object.set("usage", usage.to_js());
        }
        set_optional(&mut object, "status", &self.status);
        set_optional(&mut object, "error", &self.error);
        set_optional(&mut object, "endedAt", &self.ended_at);
        JsValue::Object(object)
    }
}

impl ExportItem {
    fn to_js(&self, calls: &[ExportToolCall]) -> JsValue {
        let mut object = JsObject::new();
        match self {
            ExportItem::User {
                at,
                text,
                images,
                documents,
            } => {
                object.set("kind", JsValue::from("user"));
                set_optional(&mut object, "at", at);
                if !is_nullish(text) {
                    object.set("text", text.clone());
                }
                object.set("images", JsValue::Array(images.clone()));
                object.set("documents", JsValue::Array(documents.clone()));
            }
            ExportItem::Assistant {
                at,
                text,
                thinking,
                calls: indexes,
            } => {
                object.set("kind", JsValue::from("assistant"));
                set_optional(&mut object, "at", at);
                object.set("text", text.clone());
                let tool_calls = indexes
                    .iter()
                    .filter_map(|index| calls.get(*index))
                    .map(ExportToolCall::to_js)
                    .collect::<Vec<_>>();
                object.set("toolCalls", JsValue::Array(tool_calls));
                set_optional(&mut object, "thinking", thinking);
            }
            ExportItem::Tool { at, call } => {
                object.set("kind", JsValue::from("tool"));
                set_optional(&mut object, "at", at);
                if let Some(record) = calls.get(*call) {
                    object.set("call", record.to_js());
                }
            }
            ExportItem::Approval {
                at,
                call_id,
                tool,
                approved,
                reason,
            } => {
                object.set("kind", JsValue::from("approval"));
                set_optional(&mut object, "at", at);
                object.set("callId", JsValue::from(call_id.clone()));
                object.set("tool", JsValue::from(tool.clone()));
                object.set("approved", JsValue::Bool(*approved));
                set_optional(&mut object, "reason", reason);
            }
        }
        JsValue::Object(object)
    }
}

fn compaction_to_js(compaction: &ExportCompaction) -> JsValue {
    let mut object = JsObject::new();
    object.set("messageIndex", JsValue::number(compaction.message_index));
    object.set("summary", JsValue::from(compaction.summary.clone()));
    set_optional(&mut object, "status", &compaction.status);
    JsValue::Object(object)
}

/// `renderJson(doc)`：两空格缩进 + 末尾换行。
fn render_json(doc: &ExportDoc) -> String {
    let mut clock = SystemClock;
    let mut object = JsObject::new();
    object.set("format", JsValue::from("meowcode.session.export"));
    object.set("version", JsValue::number(1));
    object.set("exportedAt", JsValue::from(clock.now_iso()));
    object.set("session", doc.session.to_js());
    object.set("usage", doc.usage.to_js());
    let turns = doc
        .turns
        .iter()
        .map(|turn| turn.to_js(&doc.calls))
        .collect::<Vec<_>>();
    object.set("turns", JsValue::Array(turns));
    if let Some(loose) = &doc.loose {
        object.set("loose", loose.to_js(&doc.calls));
    }
    let compactions = doc
        .compactions
        .iter()
        .map(compaction_to_js)
        .collect::<Vec<_>>();
    object.set("compactions", JsValue::Array(compactions));
    object.set("checkpoints", JsValue::Array(doc.checkpoints.clone()));
    let text = meow_learning::stringify_pretty(&JsValue::Object(object)).unwrap_or_default();
    format!("{text}\n")
}

fn text_response(content_type: &str, text: String) -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CONTENT_LENGTH, text.len().to_string())
        .header(header::CACHE_CONTROL, "no-store")
        .body(axum::body::Body::from(text))
        .unwrap_or_else(|failure| {
            error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                failure.to_string(),
            )
        })
}

/// `POST /session/export { filePath?, format?, includeThinking?, includeTools?,
/// inlineImages?, maxToolOutput? }`。
pub async fn session_export(State(state): State<AppState>, body: Bytes) -> Response {
    let value = match parse_body(&body) {
        Ok(value) => value,
        Err(response) => return response,
    };
    let sessions_dir = state.inner.catalog.sessions_dir().to_path_buf();
    let Some(file_path) = resolve_session_file(&sessions_dir, value.get("filePath")) else {
        return invalid_request("filePath must be a session file.");
    };
    let format = match value.get("format").and_then(|format| format.as_str()) {
        Some("json") => "json",
        Some("html") => "html",
        _ => "markdown",
    };
    let mut store = match load_session(&file_path) {
        Ok(store) => store,
        Err(message) => return not_found_error("export_failed", message),
    };
    let entries = store.entries().to_vec();
    let _ = store.close();

    let include_thinking = value
        .get("includeThinking")
        .map(|flag| flag != &serde_json::Value::Bool(false))
        .unwrap_or(true);
    let include_tools = value
        .get("includeTools")
        .map(|flag| flag != &serde_json::Value::Bool(false))
        .unwrap_or(true);
    let inline_images = value
        .get("inlineImages")
        .map(|flag| flag != &serde_json::Value::Bool(false))
        .unwrap_or(true);
    let max_tool_output = value
        .get("maxToolOutput")
        .and_then(|limit| limit.as_f64())
        .map(|limit| limit.max(0.0));

    let doc = build_export_doc(&entries, include_thinking, include_tools);
    let source = file_path.to_string_lossy().into_owned();
    match format {
        "json" => text_response("application/json; charset=utf-8", render_json(&doc)),
        "html" => text_response(
            "text/html; charset=utf-8",
            render_html(&doc, &source, inline_images),
        ),
        _ => text_response(
            "text/markdown; charset=utf-8",
            render_markdown(&doc, &source, inline_images, max_tool_output),
        ),
    }
}

// ---------------------------------------------------------------------------
// /session/export：Markdown 渲染（`src/agent/session-export-markdown.ts`）
// ---------------------------------------------------------------------------

const DEFAULT_MAX_TOOL_OUTPUT: f64 = 8_000.0;

fn utf16_slice(text: &str, limit: usize) -> String {
    JsString::from(text).slice_to(limit).to_string_lossy()
}

fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// `^ {0,3}(`{3,})`。
fn fence_line(line: &str) -> bool {
    let mut spaces = 0usize;
    for character in line.chars() {
        if character == ' ' && spaces < 4 {
            spaces += 1;
        } else {
            break;
        }
    }
    spaces <= 3 && line[spaces..].starts_with("```")
}

/// 用比正文更长一档的围栏包裹。
fn fenced(content: &str, lang: &str) -> String {
    let mut longest = 2usize;
    let bytes = content.as_bytes();
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index] == b'`' {
            let start = index;
            while index < bytes.len() && bytes[index] == b'`' {
                index += 1;
            }
            longest = longest.max(index - start);
        } else {
            index += 1;
        }
    }
    let marker = "`".repeat(longest + 1);
    format!("{marker}{lang}\n{content}\n{marker}")
}

fn close_unfinished_fence(text: &str) -> String {
    let fences = text.split('\n').filter(|line| fence_line(line)).count();
    if fences % 2 == 1 {
        format!("{text}\n```")
    } else {
        text.to_owned()
    }
}

fn is_word_char(character: char) -> bool {
    character.is_ascii_alphanumeric() || character == '_'
}

fn escape_tags_in_line(line: &str) -> String {
    let mut out = String::new();
    let mut index = 0usize;
    while index < line.len() {
        if line.as_bytes()[index] == b'<' {
            let mut name_at = index + 1;
            if line.as_bytes().get(name_at) == Some(&b'/') {
                name_at += 1;
            }
            let rest = line[name_at..].to_ascii_lowercase();
            let name = if rest.starts_with("details") {
                "details"
            } else if rest.starts_with("summary") {
                "summary"
            } else {
                ""
            };
            if !name.is_empty() {
                let after = name_at + name.len();
                let boundary = line[after..]
                    .chars()
                    .next()
                    .map(|character| !is_word_char(character))
                    .unwrap_or(true);
                if boundary {
                    out.push_str("&lt;");
                    out.push_str(&line[index + 1..after]);
                    index = after;
                    continue;
                }
            }
        }
        let character = line[index..].chars().next().unwrap_or(' ');
        out.push(character);
        index += character.len_utf8();
    }
    out
}

/// 代码块外把 HTML 折叠标签转义，代码块内保持原样。
fn escape_wrapper_tags(text: &str) -> String {
    let mut in_fence = false;
    let mut lines = Vec::new();
    for line in text.split('\n') {
        if fence_line(line) {
            in_fence = !in_fence;
            lines.push(line.to_owned());
            continue;
        }
        if in_fence {
            lines.push(line.to_owned());
        } else {
            lines.push(escape_tags_in_line(line));
        }
    }
    lines.join("\n")
}

fn quote_block(text: &str) -> String {
    text.split('\n')
        .map(|line| {
            if line.is_empty() {
                ">".to_owned()
            } else {
                format!("> {line}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn clip_output(text: &str, max: f64) -> String {
    let total = utf16_len(text) as f64;
    if max <= 0.0 || total <= max {
        return text.to_owned();
    }
    let cut = utf16_slice(text, max.trunc() as usize);
    format!("{cut}\n… [truncated, {} chars total]", total as i64)
}

fn value_text(value: &JsValue) -> String {
    match value {
        JsValue::Undefined => "undefined".to_owned(),
        JsValue::Null => "null".to_owned(),
        JsValue::String(text) => text.to_string_lossy(),
        JsValue::Number(number) => meow_learning::number_text(*number),
        JsValue::Bool(flag) => flag.to_string(),
        JsValue::Array(_) | JsValue::Object(_) => "[object Object]".to_owned(),
    }
}

fn render_image_md(image: &JsValue, inline: bool) -> String {
    let label = text_of(image.get("name")).unwrap_or_else(|| "image".to_owned());
    let mime = text_of(image.get("mimeType")).unwrap_or_else(|| "undefined".to_owned());
    let data = text_of(image.get("data")).filter(|value| !value.is_empty());
    let file = text_of(image.get("file")).filter(|value| !value.is_empty());
    if inline {
        if let Some(data) = &data {
            return format!("![{label}](data:{mime};base64,{data})");
        }
    }
    if let Some(file) = &file {
        let prefix = if inline { "" } else { "assets/" };
        return format!("![{label}]({prefix}{file})");
    }
    if let Some(data) = &data {
        return format!("![{label}](data:{mime};base64,{data})");
    }
    format!("*[{label}]*")
}

fn render_input_md(input: &JsValue) -> String {
    let text = meow_learning::stringify_pretty(input).unwrap_or_else(|| value_text(input));
    fenced(&text, "json")
}

fn render_tool_block(items: &[ExportItem], calls: &[ExportToolCall], max_output: f64) -> String {
    let tools = items
        .iter()
        .filter_map(|item| match item {
            ExportItem::Tool { call, .. } => calls.get(*call),
            _ => None,
        })
        .collect::<Vec<_>>();
    if tools.is_empty() {
        return String::new();
    }
    let mut unique: Vec<&str> = Vec::new();
    for call in &tools {
        if !unique.contains(&call.tool.as_str()) {
            unique.push(&call.tool);
        }
    }
    let summary = format!("Tool calls ×{} · {}", tools.len(), unique.join(", "));
    let body = tools
        .iter()
        .enumerate()
        .map(|(index, call)| {
            let output = clip_output(call.output.as_deref().unwrap_or(""), max_output);
            [
                format!("#### {}. `{}`", index + 1, call.tool),
                String::new(),
                "**Input**".to_owned(),
                String::new(),
                render_input_md(&call.input),
                String::new(),
                "**Result**".to_owned(),
                String::new(),
                fenced(&output, "text"),
            ]
            .join("\n")
        })
        .collect::<Vec<_>>()
        .join("\n\n");
    [
        "<details>".to_owned(),
        format!("<summary>{summary}</summary>"),
        String::new(),
        body,
        String::new(),
        "</details>".to_owned(),
    ]
    .join("\n")
}

fn render_items_md(items: &[ExportItem], inline_images: bool) -> Vec<String> {
    let mut blocks = Vec::new();
    for item in items {
        match item {
            ExportItem::User {
                text,
                images,
                documents,
                ..
            } => {
                let text = text_of(Some(text)).unwrap_or_default();
                blocks.push(quote_block(&escape_wrapper_tags(&close_unfinished_fence(
                    &text,
                ))));
                for image in images {
                    blocks.push(render_image_md(image, inline_images));
                }
                for document in documents {
                    let name = text_of(document.get("name"))
                        .or_else(|| text_of(document.get("mimeType")))
                        .unwrap_or_else(|| "undefined".to_owned());
                    blocks.push(format!("*Document: {name}*"));
                }
            }
            ExportItem::Assistant { text, thinking, .. } => {
                if let Some(thinking) = thinking {
                    blocks.push(
                        [
                            "<details>".to_owned(),
                            "<summary>Thinking</summary>".to_owned(),
                            String::new(),
                            meow_store::js::trim_js(thinking).to_owned(),
                            String::new(),
                            "</details>".to_owned(),
                        ]
                        .join("\n"),
                    );
                }
                let text = text_of(Some(text)).unwrap_or_default();
                if !meow_store::js::trim_js(&text).is_empty() {
                    blocks.push(escape_wrapper_tags(&close_unfinished_fence(&text)));
                }
            }
            ExportItem::Approval {
                tool,
                approved,
                reason,
                ..
            } => {
                let verdict = if *approved { "approved" } else { "denied" };
                let extra = reason
                    .as_deref()
                    .map(|reason| format!(" ({reason})"))
                    .unwrap_or_default();
                blocks.push(format!("> **Approval**: `{tool}` → {verdict}{extra}"));
            }
            ExportItem::Tool { .. } => {}
        }
    }
    blocks
}

fn render_turn_md(
    turn: &ExportTurn,
    calls: &[ExportToolCall],
    inline_images: bool,
    max: f64,
) -> String {
    let mut blocks = render_items_md(&turn.items, inline_images);
    let tool_block = render_tool_block(&turn.items, calls, max);
    if !tool_block.is_empty() {
        blocks.push(tool_block);
    }
    if blocks.is_empty() {
        return String::new();
    }
    let heading = match (&turn.status, &turn.error) {
        (Some(status), _) if status != "completed" => {
            let suffix = turn
                .error
                .as_deref()
                .map(|error| format!(" — {error}"))
                .unwrap_or_default();
            format!("> **Turn status**: {status}{suffix}\n\n")
        }
        _ => String::new(),
    };
    format!("{heading}{}", blocks.join("\n\n"))
}

fn format_usage(usage: &ExportUsage) -> String {
    let mut parts = Vec::new();
    if usage.input_tokens != 0.0 {
        parts.push(format!(
            "in {}",
            meow_learning::number_text(usage.input_tokens)
        ));
    }
    if usage.output_tokens != 0.0 {
        parts.push(format!(
            "out {}",
            meow_learning::number_text(usage.output_tokens)
        ));
    }
    if usage.cache_read_tokens != 0.0 {
        parts.push(format!(
            "cache read {}",
            meow_learning::number_text(usage.cache_read_tokens)
        ));
    }
    if usage.cache_write_tokens != 0.0 {
        parts.push(format!(
            "cache write {}",
            meow_learning::number_text(usage.cache_write_tokens)
        ));
    }
    parts.join(" · ")
}

fn push_meta(meta: &mut Vec<String>, label: &str, value: Option<String>) {
    if let Some(value) = value {
        if !meow_store::js::trim_js(&value).is_empty() {
            meta.push(format!("- {label}: {value}"));
        }
    }
}

fn render_markdown(
    doc: &ExportDoc,
    source: &str,
    inline_images: bool,
    max_tool_output: Option<f64>,
) -> String {
    let max_output = max_tool_output.unwrap_or(DEFAULT_MAX_TOOL_OUTPUT);
    let mut clock = SystemClock;
    let exported_at = clock.now_iso();
    let trimmed_title = meow_store::js::trim_js(&doc.session.title);
    let title = if trimmed_title.is_empty() {
        format!("Session {}", utf16_slice(&doc.session.id, 8))
    } else {
        trimmed_title.to_owned()
    };

    let mut meta = vec![format!("# {title}"), String::new()];
    push_meta(
        &mut meta,
        "Session ID",
        Some(format!("`{}`", doc.session.id)),
    );
    push_meta(
        &mut meta,
        "Workspace",
        Some(format!("`{}`", doc.session.cwd)),
    );
    push_meta(&mut meta, "Created", Some(doc.session.created_at.clone()));
    push_meta(
        &mut meta,
        "Messages",
        Some(meow_learning::number_text(doc.session.message_count)),
    );
    if doc.session.provider_id.is_some() || doc.session.model.is_some() {
        push_meta(
            &mut meta,
            "Model",
            Some(format!(
                "`{} / {}`",
                doc.session.provider_id.as_deref().unwrap_or("?"),
                doc.session.model.as_deref().unwrap_or("?")
            )),
        );
    }
    if let Some(worktree) = &doc.session.worktree {
        let branch = worktree
            .get("branch")
            .map(value_text)
            .unwrap_or_else(|| "undefined".to_owned());
        let path = worktree
            .get("path")
            .map(value_text)
            .unwrap_or_else(|| "undefined".to_owned());
        push_meta(&mut meta, "Worktree", Some(format!("{branch} ({path})")));
    }
    push_meta(&mut meta, "Usage", Some(format_usage(&doc.usage)));
    push_meta(&mut meta, "Exported", Some(exported_at));
    push_meta(&mut meta, "Source", Some(format!("`{source}`")));

    let mut sections = vec![meta.join("\n")];
    for turn in doc.turns.iter().chain(doc.loose.iter()) {
        let body = render_turn_md(turn, &doc.calls, inline_images, max_output);
        if !body.is_empty() {
            sections.push(body);
        }
    }
    for checkpoint in &doc.checkpoints {
        let label = text_of(checkpoint.get("label"))
            .map(|label| format!(" — {label}"))
            .unwrap_or_default();
        let timestamp = text_of(checkpoint.get("timestamp")).unwrap_or_default();
        let files = checkpoint
            .get("fileChanges")
            .and_then(JsValue::as_array)
            .filter(|files| !files.is_empty())
            .map(|files| {
                format!(
                    "\n\n{}",
                    files
                        .iter()
                        .map(|file| format!("- `{}`", value_text(file)))
                        .collect::<Vec<_>>()
                        .join("\n")
                )
            })
            .unwrap_or_default();
        sections.push(format!("> **Checkpoint**{label} · {timestamp}{files}"));
    }
    if !doc.compactions.is_empty() {
        let list = doc
            .compactions
            .iter()
            .enumerate()
            .map(|(index, item)| {
                format!(
                    "### Compaction {}\n\n{}",
                    index + 1,
                    meow_store::js::trim_js(&item.summary)
                )
            })
            .collect::<Vec<_>>()
            .join("\n\n");
        sections.push(format!(
            "<details>\n<summary>Compactions ×{}</summary>\n\n{list}\n\n</details>",
            doc.compactions.len()
        ));
    }

    format!("{}\n", sections.join("\n\n---\n\n"))
}

// ---------------------------------------------------------------------------
// /session/export：HTML 渲染（`src/agent/session-export-html.ts`）
// ---------------------------------------------------------------------------

fn escape_html(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for character in value.chars() {
        match character {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            other => out.push(other),
        }
    }
    out
}

fn render_image_html(image: &JsValue, inline: bool) -> String {
    let label = escape_html(&text_of(image.get("name")).unwrap_or_else(|| "image".to_owned()));
    let mime = text_of(image.get("mimeType")).unwrap_or_else(|| "undefined".to_owned());
    let data = text_of(image.get("data")).filter(|value| !value.is_empty());
    let file = text_of(image.get("file")).filter(|value| !value.is_empty());
    if inline {
        if let Some(data) = &data {
            return format!("<img alt=\"{label}\" src=\"data:{mime};base64,{data}\">");
        }
    }
    if let Some(file) = &file {
        let prefix = if inline { "" } else { "assets/" };
        return format!(
            "<img alt=\"{label}\" src=\"{prefix}{}\">",
            escape_html(file)
        );
    }
    if let Some(data) = &data {
        return format!("<img alt=\"{label}\" src=\"data:{mime};base64,{data}\">");
    }
    format!("<span class=\"muted\">[{label}]</span>")
}

fn render_items_html(
    items: &[ExportItem],
    calls: &[ExportToolCall],
    inline_images: bool,
) -> String {
    let mut parts: Vec<String> = Vec::new();
    for item in items {
        match item {
            ExportItem::User { text, images, .. } => {
                let text = text_of(Some(text)).unwrap_or_default();
                parts.push(format!(
                    "<div class=\"user\">{}</div>",
                    escape_html(&text).replace('\n', "<br>")
                ));
                for image in images {
                    parts.push(render_image_html(image, inline_images));
                }
            }
            ExportItem::Assistant { text, thinking, .. } => {
                if let Some(thinking) = thinking {
                    parts.push(format!(
                        "<details class=\"thinking\"><summary>Thinking</summary><pre>{}</pre></details>",
                        escape_html(thinking)
                    ));
                }
                let text = text_of(Some(text)).unwrap_or_default();
                if !meow_store::js::trim_js(&text).is_empty() {
                    parts.push(format!(
                        "<div class=\"assistant\">{}</div>",
                        escape_html(&text).replace('\n', "<br>")
                    ));
                }
            }
            ExportItem::Approval {
                tool,
                approved,
                reason,
                ..
            } => {
                let verdict = if *approved { "approved" } else { "denied" };
                let reason = reason
                    .as_deref()
                    .map(|reason| format!(" ({})", escape_html(reason)))
                    .unwrap_or_default();
                parts.push(format!(
                    "<div class=\"approval\">Approval: <code>{}</code> → {verdict}{reason}</div>",
                    escape_html(tool)
                ));
            }
            ExportItem::Tool { .. } => {}
        }
    }

    let tools = items
        .iter()
        .filter_map(|item| match item {
            ExportItem::Tool { call, .. } => calls.get(*call),
            _ => None,
        })
        .collect::<Vec<_>>();
    if !tools.is_empty() {
        let mut names: Vec<&str> = Vec::new();
        for call in &tools {
            if !names.contains(&call.tool.as_str()) {
                names.push(&call.tool);
            }
        }
        let body = tools
            .iter()
            .enumerate()
            .map(|(index, call)| {
                format!(
                    "<div class=\"tool\"><strong>{}. <code>{}</code></strong><pre>{}</pre><pre class=\"result\">{}</pre></div>",
                    index + 1,
                    escape_html(&call.tool),
                    escape_html(&meow_learning::stringify_pretty(&call.input).unwrap_or_default()),
                    escape_html(call.output.as_deref().unwrap_or(""))
                )
            })
            .collect::<Vec<_>>()
            .join("");
        parts.push(format!(
            "<details class=\"tools\"><summary>Tool calls ×{} · {}</summary>{body}</details>",
            tools.len(),
            escape_html(&names.join(", "))
        ));
    }
    parts.join("\n")
}

const HTML_TEMPLATE: &str = r#"<!doctype html>
<html lang="zh-CN">
<head>
<meta charset="utf-8">
<meta http-equiv="Content-Security-Policy" content="default-src 'none'; img-src data:; style-src 'unsafe-inline'">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>%TITLE%</title>
<style>
  :root { color-scheme: light dark; --bg: #ffffff; --fg: #1f2328; --muted: #6b7280; --border: #e5e7eb; --card: #f6f7f9; --user: #eef4ff; }
  @media (prefers-color-scheme: dark) { :root { --bg: #16181d; --fg: #e6e8eb; --muted: #9aa1ab; --border: #2b2f36; --card: #1d2026; --user: #1e2735; } }
  body { margin: 0; padding: 32px 20px 64px; background: var(--bg); color: var(--fg);
         font: 15px/1.7 -apple-system, "Segoe UI", "PingFang SC", "Microsoft YaHei", sans-serif; }
  main { max-width: 860px; margin: 0 auto; }
  h1 { font-size: 22px; margin: 0 0 16px; }
  ul.meta { list-style: none; padding: 14px 16px; margin: 0 0 24px; background: var(--card); border: 1px solid var(--border); border-radius: 10px; }
  ul.meta li { display: flex; gap: 12px; font-size: 13px; }
  ul.meta .k { color: var(--muted); min-width: 92px; }
  ul.meta .v { word-break: break-all; }
  .turn { border-top: 1px solid var(--border); padding-top: 20px; margin-top: 20px; }
  .user { background: var(--user); border-radius: 10px; padding: 10px 14px; margin: 12px 0; }
  .assistant { margin: 12px 0; white-space: pre-wrap; }
  .thinking pre, .tool pre { background: var(--card); border: 1px solid var(--border); border-radius: 8px; padding: 10px 12px; overflow-x: auto; font-size: 12.5px; }
  details { margin: 10px 0; }
  summary { cursor: pointer; color: var(--muted); font-size: 13px; }
  .tool { margin: 10px 0; }
  .tool .result { max-height: 360px; }
  .approval, .status { color: var(--muted); font-size: 13px; margin: 8px 0; }
  img { max-width: 100%; border-radius: 8px; margin: 8px 0; }
  code { font-family: ui-monospace, Consolas, monospace; }
</style>
</head>
<body>
<main>
<h1>%TITLE%</h1>
<ul class="meta">%META%</ul>
%TURNS%
</main>
</body>
</html>
"#;

fn render_html(doc: &ExportDoc, _source: &str, inline_images: bool) -> String {
    let mut clock = SystemClock;
    let exported_at = clock.now_iso();
    let trimmed_title = meow_store::js::trim_js(&doc.session.title);
    let title = if trimmed_title.is_empty() {
        format!("Session {}", utf16_slice(&doc.session.id, 8))
    } else {
        trimmed_title.to_owned()
    };

    let mut turns = Vec::new();
    for turn in doc.turns.iter().chain(doc.loose.iter()) {
        let body = render_items_html(&turn.items, &doc.calls, inline_images);
        if body.is_empty() {
            continue;
        }
        let status = match (&turn.status, &turn.error) {
            (Some(status), _) if status != "completed" => {
                let suffix = turn
                    .error
                    .as_deref()
                    .map(|error| format!(" — {}", escape_html(error)))
                    .unwrap_or_default();
                format!(
                    "<div class=\"status\">Turn status: {}{suffix}</div>",
                    escape_html(status)
                )
            }
            _ => String::new(),
        };
        turns.push(format!("<section class=\"turn\">{status}{body}</section>"));
    }

    let mut meta = Vec::new();
    let mut push = |label: &str, value: String| {
        meta.push(format!(
            "<li><span class=\"k\">{}</span><span class=\"v\">{}</span></li>",
            escape_html(label),
            escape_html(&value)
        ));
    };
    push("Session ID", doc.session.id.clone());
    push("Workspace", doc.session.cwd.clone());
    push("Created", doc.session.created_at.clone());
    push(
        "Messages",
        meow_learning::number_text(doc.session.message_count),
    );
    if doc.session.model.is_some() {
        push(
            "Model",
            format!(
                "{} / {}",
                doc.session.provider_id.as_deref().unwrap_or("?"),
                doc.session.model.as_deref().unwrap_or("?")
            ),
        );
    }
    push("Exported", exported_at);

    HTML_TEMPLATE
        .replace("%TITLE%", &escape_html(&title))
        .replace("%META%", &meta.join(""))
        .replace("%TURNS%", &turns.join("\n"))
}
