//! 会话/代码双回滚：`POST /session/rewind`、`GET /session/rewind/undoable`、
//! `POST /session/rewind/undo`（↔ `src/server/server.ts:2498`、`:2646`、`:2667`）。
//!
//! 引擎全部来自 `meow-snapshot`（`planRewind` / `applyRewind` / `planUndo` / `applyUndo` /
//! `findUndoable`）；本模块只做三件事：把 HTTP 请求翻译成引擎参数、把引擎结果拼成 Node
//! 的响应形状、补上 Node route 里属于「会话接线」的两段副作用——
//!
//! 1. **派生会话**（both / conversation 模式）：`deriveSessionAtCheckpoint` 没有搬进 Rust，
//!    这里按 `src/server/session-derive.ts` 的口径实现（截断、header 带 `snapshotOwnerId`、
//!    资产整目录复制、孤立 `turn_start` 剔除、标题后缀）。
//! 2. **rewind 留痕**：`applyRewind` 不追加 entry（Node 由 route 在切换后用 live store 补），
//!    这里在应用成功后把 `{type:"rewind",…}` 追加到回滚后所在的会话文件。
//!
//! # 会话视图从哪儿取
//!
//! Node 读 `runtime.current`（进程内 live 的 `SessionStore`）与 `runtime.snapshotStoreOf`
//! （内存 state 与打点共用）。旁路没有 runtime，只能从磁盘重建：
//!
//! - 当前会话：`state.json` 的 `lastSessionFile`（与 `/session/plan` 等只读路由同一条来源）；
//! - 显式 `filePath`：只接受 sessions 目录顶层的 `.jsonl`（复刻 `resolveSessionFile`）；
//! - 会话视图：`SessionStore::load` 逐行解析，取 header 里的 `id` / `cwd` /
//!   `snapshotOwnerId` 与条目里的 checkpoint / rewind；
//! - 快照存储：`<sessionsDir>/snapshots/<snapshotOwnerId>`，冲突基线来自
//!   `SnapshotStore::ensure_state()`（优先快照目录的 `state.json`，缺失时从最新索引播种）。
//!
//! # 与 Node 的已知偏差
//!
//! - **`session_busy`**：已覆盖队列 / 活跃子 Agent；Node 还会把压缩 / 待审批 / 后台任务算忙，
//!   Rust 暂未按会话细分。
//! - **磁盘 vs 内存**：Node 的写队列还没刷盘时，Rust 会少看到最后几条条目（所有读路由的已知
//!   偏差）。回滚本身的文件内容比较不受影响（比较的是磁盘）。
//!
//! 契约：`meowcode-rs/fixtures/rewind-routes/cases.json` +
//! `scripts/rust-rewind-routes-contract.mjs` + `tests/rewind.rs`。

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use meow_protocol::ErrorBody;
use meow_session::json::{JsObject, JsValue};
use meow_session::{Clock as SessionClock, IdSource, SessionStore, env as session_env};
use meow_snapshot::clock::{Clock as RewindClock, RandomIds, RewindIds, SystemClock};
use meow_snapshot::{
    DerivedSession, PlanCache, RewindEnv, RewindError, RewindMode, SessionEntry, SessionView,
    SnapshotStore, SnapshotStoreOptions, apply_rewind, apply_undo, find_undoable, plan_rewind,
    plan_undo,
};
use serde_json::{Map, Value};

use crate::{AppState, json_response, json_text};

/// `resolveSessionFile` 的拒绝文案（`server.ts:2519` 之前那条三元分支）。
const NO_SESSION_TO_REWIND: &str = "No session to rewind.";
/// `readJsonBody` 空 body 当 `{}`；解析失败由全局 catch 兜成 400。
fn invalid_request(message: impl Into<String>) -> Response {
    json_response(
        StatusCode::BAD_REQUEST,
        &ErrorBody::new("invalid_request", message.into()),
    )
}

fn route_error(status: StatusCode, code: &str, message: impl Into<String>) -> Response {
    json_response(status, &ErrorBody::new(code, message.into()))
}

fn internal(code: &str, message: impl Into<String>) -> Response {
    route_error(StatusCode::INTERNAL_SERVER_ERROR, code, message)
}

/// `readJsonBody`：空 body 就是 `{}`。
fn parse_body(body: &Bytes) -> Result<Value, String> {
    if body.is_empty() {
        return Ok(Value::Object(Map::new()));
    }
    serde_json::from_slice::<Value>(body).map_err(|error| error.to_string())
}

/// JS 的真值判断（`if (value)`）：只想避开 `false` / `0` / `""` / `null` 这几种。
fn js_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64().is_some_and(|value| value != 0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

fn plan_cache() -> &'static Mutex<PlanCache> {
    static CELL: OnceLock<Mutex<PlanCache>> = OnceLock::new();
    CELL.get_or_init(|| Mutex::new(PlanCache::new()))
}

/// `readRewindEnvDefaults()`：只有显式 `0` / `false` 关掉快照；其余值（含空串）视为开启。
fn rewind_enabled() -> bool {
    match std::env::var("MEOWCODE_REWIND") {
        Ok(raw) if !raw.trim().is_empty() => {
            let value = raw.trim().to_ascii_lowercase();
            value != "0" && value != "false"
        }
        _ => true,
    }
}

fn positive_env(name: &str) -> Option<f64> {
    let raw = std::env::var(name).ok()?;
    let value: f64 = raw.trim().parse().ok()?;
    (value.is_finite() && value > 0.0).then_some(value)
}

/// `runtime.snapshotFor(session)`：目录 = `<sessionsDir>/snapshots/<ownerId>`，cwd 取会话头。
///
/// 进程内不缓存 store 实例（旁路是单请求生命周期），但读写到的 `state.json` 会补上内存态：
/// 冲突基线与 Node 的 `ensureState()` 同源。
fn snapshot_store(state: &AppState, owner_id: &str, cwd: &str) -> Option<SnapshotStore> {
    if !rewind_enabled() {
        return None;
    }
    let dir = state
        .inner
        .catalog
        .sessions_dir()
        .join("snapshots")
        .join(owner_id);
    let mut options = SnapshotStoreOptions::new(dir, cwd);
    if let Some(max_mb) = positive_env("MEOWCODE_REWIND_MAX_MB") {
        options.max_blob_bytes = (max_mb * 1024.0 * 1024.0).round().max(64.0 * 1024.0) as u64;
    }
    if let Some(keep) = positive_env("MEOWCODE_REWIND_KEEP") {
        options.keep_checkpoints = keep.round() as usize;
    }
    Some(SnapshotStore::new(options))
}

/// `path.resolve()` + 只接受 sessions 目录顶层的 `.jsonl`（`resolveSessionFile`）。
fn resolve_session_file(sessions_dir: &Path, input: &str) -> Option<PathBuf> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }
    let raw = Path::new(trimmed);
    let resolved = if raw.is_absolute() {
        normalize_path(raw)
    } else {
        let cwd = std::env::current_dir().ok()?;
        normalize_path(&cwd.join(raw))
    };
    let parent = resolved.parent()?;
    if normalize_path(parent) != normalize_path(sessions_dir) {
        return None;
    }
    let name = resolved.file_name()?.to_str()?;
    if !name.ends_with(".jsonl") {
        return None;
    }
    Some(resolved)
}

/// `path.resolve` 的 `.` / `..` 归一化（不跟随符号链接，Node 也不跟）。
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

fn current_session_file(sessions_dir: &Path) -> Option<PathBuf> {
    meow_store::history::current_session_file(sessions_dir)
}

fn text_of(value: Option<&JsValue>) -> Option<String> {
    value
        .and_then(JsValue::as_string)
        .map(|text| text.to_string_lossy())
}

fn entry_kind(entry: &JsValue) -> Option<String> {
    text_of(entry.get("type"))
}

/// 会话文件 + 回滚引擎需要的视图（条目原文留给派生会话用）。
struct LoadedSession {
    view: SessionView,
    entries: Vec<JsValue>,
    header: JsValue,
    header_cwd: String,
    owner_id: String,
}

fn to_json(value: &JsValue) -> Result<Value, String> {
    let text = value
        .stringify()
        .ok_or_else(|| "failed to serialize a session entry".to_owned())?;
    serde_json::from_str(&text).map_err(|error| error.to_string())
}

/// `SessionStore.load` + `runtime` 读到的那些字段（id / cwd / entries / lastRewind）。
fn load_session(file: &Path) -> Result<LoadedSession, String> {
    let store = SessionStore::load(file).map_err(|error| error.to_string())?;
    let entries = store.entries().to_vec();
    let header = entries
        .first()
        .cloned()
        .ok_or_else(|| "Session header is missing.".to_owned())?;
    if entry_kind(&header).as_deref() != Some("session") {
        return Err("Session header is missing.".to_owned());
    }
    let id = text_of(header.get("id")).ok_or_else(|| "Session header is missing.".to_owned())?;
    let header_cwd =
        text_of(header.get("cwd")).ok_or_else(|| "Session header is missing.".to_owned())?;
    let owner_id = text_of(header.get("snapshotOwnerId"))
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| id.clone());

    let mut view_entries = Vec::with_capacity(entries.len());
    let mut message_count = 0u64;
    let mut last_rewind = None;
    for entry in &entries {
        let value = to_json(entry)?;
        let parsed: SessionEntry =
            serde_json::from_value(value.clone()).map_err(|error| error.to_string())?;
        if parsed.is_message() {
            message_count += 1;
        }
        if parsed.kind == "rewind" {
            last_rewind = serde_json::from_value(value).ok();
        }
        view_entries.push(parsed);
    }
    let view = SessionView {
        id,
        file_path: file.to_string_lossy().into_owned(),
        cwd: header_cwd.clone(),
        entries: view_entries,
        message_count,
        last_rewind,
    };
    Ok(LoadedSession {
        view,
        entries,
        header,
        header_cwd,
        owner_id,
    })
}

/// `session.title`：最后一条 `title` 条目。
fn session_title(entries: &[JsValue]) -> Option<String> {
    entries
        .iter()
        .rev()
        .find(|entry| entry_kind(entry).as_deref() == Some("title"))
        .and_then(|entry| text_of(entry.get("title")))
        .filter(|title| !title.is_empty())
}

fn rewind_env<'a>(clock: &'a SystemClock, ids: &'a mut dyn RewindIds) -> RewindEnv<'a> {
    RewindEnv { clock, ids }
}

fn map_plan_error(error: RewindError) -> Response {
    let message = error.message();
    match error.code_str() {
        Some("needs_force" | "cwd_changed") => {
            route_error(StatusCode::CONFLICT, error.code_str().unwrap(), message)
        }
        Some("apply_failed" | "derive_failed" | "blob_missing") => {
            internal(error.code_str().unwrap(), message)
        }
        Some(code) => route_error(StatusCode::BAD_REQUEST, code, message),
        None => internal("rewind_failed", message),
    }
}

fn map_undo_error(error: RewindError) -> Response {
    let message = error.message();
    match error.code_str() {
        Some("needs_force") => route_error(StatusCode::CONFLICT, "needs_force", message),
        Some(code) => route_error(StatusCode::BAD_REQUEST, code, message),
        None => internal("undo_failed", message),
    }
}

/// POST /session/rewind ← `{ checkpointId, mode?, dryRun?, planId?, force?, keepNewFiles?, filePath? }`
pub async fn session_rewind(State(state): State<AppState>, body: Bytes) -> Response {
    let json = match parse_body(&body) {
        Ok(value) => value,
        Err(message) => return invalid_request(message),
    };
    let checkpoint_id = json
        .get("checkpointId")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    let mode = match json.get("mode").and_then(Value::as_str) {
        Some("conversation") => RewindMode::Conversation,
        Some("code") => RewindMode::Code,
        _ => RewindMode::Both,
    };
    let dry_run = json.get("dryRun") != Some(&Value::Bool(false));
    let keep_new_files = json.get("keepNewFiles") == Some(&Value::Bool(true));
    let force = json.get("force") == Some(&Value::Bool(true));
    let sessions_dir = state.inner.catalog.sessions_dir().to_path_buf();
    if checkpoint_id.is_empty() {
        return invalid_request("checkpointId is required.");
    }

    let requested = match json.get("filePath").filter(|value| js_truthy(value)) {
        Some(value) => match value
            .as_str()
            .and_then(|input| resolve_session_file(&sessions_dir, input))
        {
            Some(path) => Some(path),
            None => return invalid_request(NO_SESSION_TO_REWIND),
        },
        None => current_session_file(&sessions_dir).filter(|path| path.is_file()),
    };
    let Some(file) = requested else {
        return invalid_request(NO_SESSION_TO_REWIND);
    };
    if crate::routes_session_manage::session_has_pending_work(&file) {
        return route_error(
            StatusCode::CONFLICT,
            "session_busy",
            "该会话还在生成、排队或等待审批，停止后再回滚。",
        );
    }

    let plan_id = json
        .get("planId")
        .filter(|value| js_truthy(value))
        .and_then(Value::as_str)
        .map(str::to_owned);

    let result = tokio::task::spawn_blocking(move || {
        rewind_impl(
            &state,
            &sessions_dir,
            &file,
            &checkpoint_id,
            mode,
            dry_run,
            keep_new_files,
            force,
            plan_id.as_deref(),
        )
    })
    .await;
    match result {
        Ok(response) => response,
        Err(error) => internal("rewind_failed", error.to_string()),
    }
}

#[allow(clippy::too_many_arguments)]
fn rewind_impl(
    state: &AppState,
    sessions_dir: &Path,
    file: &Path,
    checkpoint_id: &str,
    mode: RewindMode,
    dry_run: bool,
    keep_new_files: bool,
    force: bool,
    plan_id: Option<&str>,
) -> Response {
    let source = match load_session(file) {
        Ok(session) => session,
        Err(message) => return internal("rewind_failed", message),
    };
    let Some(mut store) = snapshot_store(state, &source.owner_id, &source.header_cwd) else {
        return route_error(
            StatusCode::BAD_REQUEST,
            "no_snapshot",
            "文件快照已关闭，无法回滚代码（可仅回滚对话）。",
        );
    };
    let clock = SystemClock;
    let mut ids = RandomIds::default();
    let mut env = rewind_env(&clock, &mut ids);

    if dry_run {
        return match plan_rewind(
            &source.view,
            checkpoint_id,
            mode,
            &mut store,
            keep_new_files,
            &mut env,
        ) {
            Ok(plan) => {
                {
                    let mut cache = plan_cache()
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    cache.put(plan.clone(), clock.now_ms());
                }
                json_text(StatusCode::OK, plan.to_value().to_string())
            }
            Err(error) => map_plan_error(error),
        };
    }

    let cached = plan_id.and_then(|plan_id| {
        plan_cache()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take(plan_id, clock.now_ms())
    });
    let Some(plan) = cached.filter(|plan| plan.checkpoint.id == checkpoint_id) else {
        return route_error(
            StatusCode::BAD_REQUEST,
            "plan_expired",
            "预览已过期，请重新预览后再回滚。",
        );
    };

    // Node 的 apply 复用 dryRun 时那个 store 实例的内存 state（planRewind 里 ensureState 过）；
    // 旁路每个请求新建 store，这里补一次同口径的播种，state.json 才不会丢掉未改动的路径。
    store.ensure_state();
    let state_before = store.state_snapshot();
    let derive_context = DeriveContext {
        sessions_dir: sessions_dir.to_path_buf(),
        source_id: source.view.id.clone(),
        cwd: source.header_cwd.clone(),
        owner_id: source.owner_id.clone(),
        header: source.header.clone(),
        entries: source.entries.clone(),
        title: session_title(&source.entries),
    };
    let mut derived_outcome: Option<DeriveOutcome> = None;
    let mut derive = |plan: &meow_snapshot::RewindPlan| -> Result<DerivedSession, RewindError> {
        let outcome =
            derive_session_at_checkpoint(&derive_context, &plan.checkpoint.id, "（回滚）")
                .map_err(RewindError::derive_failed)?;
        // `switchSession` + `rememberActiveSession`：派生的会话文件成为「当前会话」
        meow_store::session_state::SessionStateStore::new(&derive_context.sessions_dir)
            .remember_active_session(&outcome.file_path)
            .map_err(|error| RewindError::derive_failed(error.to_string()))?;
        crate::node_peer::emit_session_start(&outcome.id, &derive_context.cwd);
        let derived = DerivedSession {
            id: outcome.id.clone(),
            file_path: outcome.file_path.to_string_lossy().into_owned(),
        };
        derived_outcome = Some(outcome);
        Ok(derived)
    };
    let derive_fn: Option<meow_snapshot::DeriveFn<'_>> =
        (mode != RewindMode::Code).then_some(&mut derive);

    let applied = apply_rewind(&source.view, &plan, &mut store, force, derive_fn, &mut env);
    let applied = match applied {
        Ok(result) => result,
        Err(error) => return map_plan_error(error),
    };
    rewrite_node_state_order(store.dir(), &state_before, &plan);

    let entry_file = derived_outcome
        .as_ref()
        .map(|outcome| outcome.file_path.clone())
        .unwrap_or_else(|| file.to_path_buf());
    if let Err(message) = append_rewind_entry(
        &entry_file,
        &plan.checkpoint.id,
        plan.mode,
        &applied.rewind_id,
        derived_outcome.as_ref().map(|outcome| outcome.id.as_str()),
        &source.view.id,
        applied.applied + applied.deleted,
    ) {
        return internal("rewind_failed", message);
    }
    publish_files_rewound(
        state,
        &source.view.id,
        &plan.checkpoint.id,
        applied.applied,
        applied.deleted,
    );

    let mut object = Map::new();
    object.insert(
        "rewindId".to_owned(),
        Value::String(applied.rewind_id.clone()),
    );
    object.insert("applied".to_owned(), Value::from(applied.applied));
    object.insert("deleted".to_owned(), Value::from(applied.deleted));
    if let Some(outcome) = derived_outcome {
        object.insert("id".to_owned(), Value::String(outcome.id));
        object.insert(
            "filePath".to_owned(),
            Value::String(outcome.file_path.to_string_lossy().into_owned()),
        );
        object.insert("cwd".to_owned(), Value::String(outcome.cwd));
        object.insert("createdAt".to_owned(), Value::String(outcome.created_at));
        object.insert(
            "title".to_owned(),
            outcome.title.map(Value::String).unwrap_or(Value::Null),
        );
    }
    json_text(StatusCode::OK, Value::Object(object).to_string())
}

/// `applyRewind` 里 `store.assignState(nextTarget)` + `store.forget(delete)` 之后的
/// `state.json` 键序。
///
/// `serde_json::Map` 的 `remove` 是 `swap_remove`（被删项的位置由最后一项顶上来），
/// 而 Node 的 `Map.delete` 不改变其余键的位置；引擎已经把文件写出去，这里按 Node 的
/// 语义重排一遍再覆盖写，保证下一次回滚读到的基线与 Node 逐字节一致。
fn rewrite_node_state_order(
    dir: &Path,
    before: &meow_snapshot::SnapshotFiles,
    plan: &meow_snapshot::RewindPlan,
) {
    use meow_snapshot::FileAction;

    let mut ordered = meow_snapshot::SnapshotFiles::new();
    for (path, value) in before.iter() {
        let changed = plan
            .files
            .iter()
            .find(|file| &file.path == path && file.action != FileAction::Unchanged);
        match changed {
            Some(file) if file.action == FileAction::Delete => continue,
            Some(file) => {
                let sha = file.target.as_ref().and_then(|target| target.as_deref());
                ordered.set_sha(path.clone(), sha);
            }
            None => match value {
                Value::String(sha) => ordered.set_sha(path.clone(), Some(sha)),
                _ => ordered.set_sha(path.clone(), None),
            },
        }
    }
    for file in &plan.files {
        if before.contains_key(&file.path) {
            continue;
        }
        if let Some(target) = file.target.as_ref().and_then(|target| target.as_deref()) {
            ordered.set_sha(file.path.clone(), Some(target));
        }
    }
    let file = dir.join("state.json");
    let text = ordered.to_value().to_string();
    if fs::read_to_string(&file).is_ok_and(|current| current == text) {
        return;
    }
    // 顺序只影响下一次回滚读到的基线；写不进去时保留引擎写出的内容，绝不因此让回滚报错。
    let tmp = dir.join("state.json.rewind-order.tmp");
    let written = fs::write(&tmp, &text).and_then(|()| fs::rename(&tmp, &file));
    if let Err(error) = written {
        let _ = fs::remove_file(&tmp);
        eprintln!("[meow-agent-server] could not reorder state.json: {error}");
    }
}

/// `appendRewind`：`{type,id,parentId,timestamp}` + 传入字段，键序即落盘顺序。
#[allow(clippy::too_many_arguments)]
fn append_rewind_entry(
    session_file: &Path,
    checkpoint_id: &str,
    mode: RewindMode,
    journal: &str,
    derived_session_id: Option<&str>,
    source_session_id: &str,
    file_count: u64,
) -> Result<(), String> {
    let mut store = SessionStore::load(session_file).map_err(|error| error.to_string())?;
    let mut input = JsObject::new();
    input.set("checkpointId", JsValue::from(checkpoint_id));
    input.set("mode", JsValue::from(mode.as_str()));
    input.set("journal", JsValue::from(journal));
    if let Some(derived) = derived_session_id {
        input.set("derivedSessionId", JsValue::from(derived));
    }
    input.set("sourceSessionId", JsValue::from(source_session_id));
    input.set("fileCount", JsValue::number(file_count as f64));
    store
        .append_rewind(&JsValue::Object(input))
        .map_err(|error| error.to_string())?;
    store.close().map_err(|error| error.to_string())
}

// ---- 派生会话（`session-derive.ts` 的等价实现）----

struct DeriveContext {
    sessions_dir: PathBuf,
    source_id: String,
    cwd: String,
    owner_id: String,
    header: JsValue,
    entries: Vec<JsValue>,
    title: Option<String>,
}

struct DeriveOutcome {
    id: String,
    file_path: PathBuf,
    cwd: String,
    created_at: String,
    title: Option<String>,
}

fn is_message_entry(entry: &JsValue) -> bool {
    entry_kind(entry).is_some_and(|kind| kind == "message")
}

fn derive_session_at_checkpoint(
    context: &DeriveContext,
    checkpoint_id: &str,
    title_suffix: &str,
) -> Result<DeriveOutcome, String> {
    let cut_index = context
        .entries
        .iter()
        .position(|entry| {
            entry_kind(entry).as_deref() == Some("checkpoint")
                && text_of(entry.get("id")).as_deref() == Some(checkpoint_id)
        })
        .ok_or_else(|| "Checkpoint not found in this session.".to_owned())?;
    let checkpoint_label =
        text_of(context.entries[cut_index].get("label")).filter(|label| !label.is_empty());

    let source_header_id =
        text_of(context.header.get("id")).ok_or_else(|| "Session header is missing.".to_owned())?;
    let root_session_id = text_of(context.header.get("rootSessionId"))
        .filter(|value| !value.is_empty())
        .unwrap_or(source_header_id);

    let mut ids = session_env::RandomIds::default();
    let mut clock = session_env::SystemClock;
    let derived_id = ids.next_uuid();
    let created_at = clock.now_iso();

    let mut header = JsObject::new();
    header.set("type", JsValue::from("session"));
    header.set("version", JsValue::number(2.0));
    header.set("id", JsValue::from(derived_id.clone()));
    header.set("cwd", JsValue::from(context.cwd.clone()));
    header.set("createdAt", JsValue::from(created_at.clone()));
    header.set("parentSessionId", JsValue::from(context.source_id.clone()));
    header.set("rootSessionId", JsValue::from(root_session_id));
    header.set("snapshotOwnerId", JsValue::from(context.owner_id.clone()));
    if let Some(worktree) = context
        .header
        .get("worktree")
        .filter(|value| value.is_truthy())
    {
        header.set("worktree", worktree.clone());
    }

    // 资产整目录复制：失败降级（引用照抄，缺图静默跳过）
    let refs_rewritten = copy_assets(&context.sessions_dir, &context.source_id, &derived_id);

    let copied: Vec<&JsValue> = context
        .entries
        .iter()
        .skip(1)
        .take(cut_index.saturating_sub(1))
        .filter(|entry| {
            !matches!(
                entry_kind(entry).as_deref(),
                Some("subagent" | "rewind" | "checkpoint")
            )
        })
        .collect();
    // 尾部未配对的 turn_start 一律剔除（否则 switchSession 会恢复成假用户消息）
    let ended_turns: HashSet<String> = copied
        .iter()
        .filter(|entry| entry_kind(entry).as_deref() == Some("turn_end"))
        .filter_map(|entry| text_of(entry.get("turnId")))
        .collect();
    let kept: Vec<&JsValue> = copied
        .into_iter()
        .filter(|entry| {
            if entry_kind(entry).as_deref() != Some("turn_start") {
                return true;
            }
            text_of(entry.get("turnId")).is_some_and(|turn_id| ended_turns.contains(&turn_id))
        })
        .collect();

    let mut lines = vec![JsValue::Object(header).stringify().unwrap_or_default()];
    for entry in kept.iter().copied() {
        let line = if refs_rewritten && is_message_entry(entry) {
            rewrite_image_refs(entry, &derived_id)
        } else {
            entry.clone()
        };
        lines.push(line.stringify().unwrap_or_default());
    }

    let written_title = context.title.as_ref().map(|source_title| {
        let suffix = if title_suffix.is_empty() {
            checkpoint_label
                .as_ref()
                .map(|label| format!("（检查点：{label}）"))
                .unwrap_or_else(|| "（检查点）".to_owned())
        } else {
            title_suffix.to_owned()
        };
        truncate_utf16(&format!("{source_title}{suffix}"), 100)
    });
    if let Some(title) = &written_title {
        let mut entry = JsObject::new();
        entry.set("type", JsValue::from("title"));
        entry.set("id", JsValue::from(ids.next_entry_id()));
        entry.set("parentId", JsValue::Null);
        entry.set("timestamp", JsValue::from(clock.now_iso()));
        entry.set("title", JsValue::from(title.clone()));
        lines.push(JsValue::Object(entry).stringify().unwrap_or_default());
    }

    let content = format!("{}\n", lines.join("\n"));
    let stamp = clock.now_iso().replace([':', '.'], "-");
    let mut file_path = context
        .sessions_dir
        .join(session_file_name(&context.cwd, &stamp));
    if let Some(parent) = file_path.parent() {
        fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    let mut written = false;
    for attempt in 0..4 {
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&file_path)
        {
            Ok(mut handle) => {
                io::Write::write_all(&mut handle, content.as_bytes())
                    .map_err(|error| error.to_string())?;
                written = true;
                break;
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists && attempt < 3 => {
                let suffix = ids.next_uuid();
                let short: String = suffix.chars().take(8).collect();
                let name = file_path
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let renamed = name.replace(".jsonl", &format!("_{short}.jsonl"));
                file_path = file_path.with_file_name(renamed);
            }
            Err(error) => return Err(error.to_string()),
        }
    }
    if !written {
        return Err("Failed to create the derived session file.".to_owned());
    }

    Ok(DeriveOutcome {
        id: derived_id,
        file_path,
        cwd: context.cwd.clone(),
        created_at,
        title: written_title,
    })
}

fn rewrite_image_refs(entry: &JsValue, derived_id: &str) -> JsValue {
    let Some(object) = entry.as_object().cloned() else {
        return entry.clone();
    };
    let refs = object
        .get("imageRefs")
        .and_then(JsValue::as_array)
        .filter(|refs| !refs.is_empty());
    let Some(refs) = refs else {
        return entry.clone();
    };
    let mut rewritten = Vec::with_capacity(refs.len());
    for reference in refs {
        let mut item = reference.as_object().cloned().unwrap_or_default();
        let file = text_of(item.get("file")).unwrap_or_default();
        let second = file.split('/').nth(1).unwrap_or("");
        item.set("file", JsValue::from(format!("{derived_id}/{second}")));
        rewritten.push(JsValue::Object(item));
    }
    let mut object = object;
    object.set("imageRefs", JsValue::array(rewritten));
    JsValue::Object(object)
}

/// `cp(source, dest, {recursive:true, errorOnExist:true, force:false})` 的尽力版本。
fn copy_assets(sessions_dir: &Path, source_id: &str, derived_id: &str) -> bool {
    let source = sessions_dir.join("assets").join(source_id);
    let destination = sessions_dir.join("assets").join(derived_id);
    if !source.is_dir() || destination.exists() {
        return false;
    }
    copy_directory(&source, &destination).is_ok()
}

fn copy_directory(source: &Path, destination: &Path) -> io::Result<()> {
    fs::create_dir_all(destination)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let from = entry.path();
        let to = destination.join(entry.file_name());
        if from.is_dir() {
            copy_directory(&from, &to)?;
        } else {
            fs::copy(&from, &to)?;
        }
    }
    Ok(())
}

/// `sessionFileName(cwd, timestamp)`（`session-store.ts:2180`）。
fn session_file_name(cwd: &str, stamp: &str) -> String {
    let mut chars = cwd.chars().peekable();
    let mut prefix = String::new();
    if let Some(first) = chars.peek().copied() {
        let mut clone = chars.clone();
        clone.next();
        if first.is_ascii_alphabetic() && clone.peek() == Some(&':') {
            prefix.push(first);
            prefix.push('-');
            chars.next();
            chars.next();
            if chars.peek() == Some(&'\\') {
                chars.next();
            }
        }
    }
    let rest: String = chars.collect();
    let mut safe = String::new();
    let mut pending_dash = false;
    for character in format!("{prefix}{rest}").chars() {
        let replace = character.is_whitespace()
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

/// `str.slice(0, limit)`：按 UTF-16 码元截断。
fn truncate_utf16(text: &str, limit: usize) -> String {
    let mut units = 0usize;
    let mut out = String::new();
    for character in text.chars() {
        let width = character.len_utf16();
        if units + width > limit {
            break;
        }
        units += width;
        out.push(character);
    }
    out
}

// ---- 撤销 ----

/// GET /session/rewind/undoable → `{ undoable: object|null }`
pub async fn session_rewind_undoable(State(state): State<AppState>) -> Response {
    let sessions_dir = state.inner.catalog.sessions_dir().to_path_buf();
    let result = tokio::task::spawn_blocking(move || {
        let Some(file) = current_session_file(&sessions_dir).filter(|path| path.is_file()) else {
            return undoable_body(None);
        };
        let source = match load_session(&file) {
            Ok(session) => session,
            Err(_) => return undoable_body(None),
        };
        let Some(store) = snapshot_store(&state, &source.owner_id, &source.header_cwd) else {
            return undoable_body(None);
        };
        undoable_body(find_undoable(&source.view, &store).as_ref())
    })
    .await;
    match result {
        Ok(body) => json_text(StatusCode::OK, body),
        Err(error) => internal("rewind_failed", error.to_string()),
    }
}

fn undoable_body(undoable: Option<&meow_snapshot::UndoableRewind>) -> String {
    let mut object = Map::new();
    object.insert(
        "undoable".to_owned(),
        undoable
            .map(|value| value.to_value())
            .unwrap_or(Value::Null),
    );
    Value::Object(object).to_string()
}

/// POST /session/rewind/undo ← `{ rewindId?, dryRun?, switchBack?, force? }`
pub async fn session_rewind_undo(State(state): State<AppState>, body: Bytes) -> Response {
    let json = match parse_body(&body) {
        Ok(value) => value,
        Err(message) => return invalid_request(message),
    };
    let rewind_id = json
        .get("rewindId")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let dry_run = json.get("dryRun").is_some_and(js_truthy);
    let force = json.get("force") == Some(&Value::Bool(true));
    let switch_back = json.get("switchBack") != Some(&Value::Bool(false));
    let sessions_dir = state.inner.catalog.sessions_dir().to_path_buf();

    let result = tokio::task::spawn_blocking(move || {
        undo_impl(
            &state,
            &sessions_dir,
            rewind_id.as_deref(),
            dry_run,
            force,
            switch_back,
        )
    })
    .await;
    match result {
        Ok(response) => response,
        Err(error) => internal("undo_failed", error.to_string()),
    }
}

/// 回滚 / 撤销成功后广播 `files_rewound`，让审阅与 git 面板刷新磁盘变更。
fn publish_files_rewound(
    state: &AppState,
    session_id: &str,
    checkpoint_id: &str,
    restored: u64,
    deleted: u64,
) {
    let event = meow_events::MeowEvent::new(meow_events::EventPayload::FilesRewound(
        meow_events::FilesRewound {
            session_id: session_id.to_owned(),
            checkpoint_id: checkpoint_id.to_owned(),
            restored: meow_events::JsNumber::from(restored as f64),
            deleted: meow_events::JsNumber::from(deleted as f64),
        },
    ));
    if let Ok(value) = serde_json::from_str::<Value>(&event.to_json_string()) {
        state.inner.events.publish(&value);
    }
}

fn undo_impl(
    state: &AppState,
    sessions_dir: &Path,
    rewind_id: Option<&str>,
    dry_run: bool,
    force: bool,
    switch_back: bool,
) -> Response {
    let Some(file) = current_session_file(sessions_dir).filter(|path| path.is_file()) else {
        return route_error(StatusCode::NOT_FOUND, "no_session", "No active session.");
    };
    let source = match load_session(&file) {
        Ok(session) => session,
        Err(message) => return route_error(StatusCode::NOT_FOUND, "no_session", message),
    };
    let Some(mut store) = snapshot_store(state, &source.owner_id, &source.header_cwd) else {
        return route_error(
            StatusCode::BAD_REQUEST,
            "no_snapshot",
            "文件快照已关闭，无法撤销回滚。",
        );
    };
    let clock = SystemClock;
    let mut ids = RandomIds::default();
    let mut env = rewind_env(&clock, &mut ids);
    let (plan, journal) = match plan_undo(&source.view, &store, rewind_id, &mut env) {
        Ok(value) => value,
        Err(error) => return map_undo_error(error),
    };
    if dry_run {
        let undoable = find_undoable(&source.view, &store);
        let mut object = Map::new();
        object.insert("plan".to_owned(), plan.to_value());
        object.insert(
            "undoable".to_owned(),
            undoable
                .map(|value| value.to_value())
                .unwrap_or(Value::Null),
        );
        return json_text(StatusCode::OK, Value::Object(object).to_string());
    }

    let applied = match apply_undo(&source.view, &plan, &mut store, force) {
        Ok(result) => result,
        Err(error) => return map_undo_error(error),
    };
    // journal 用完即删：撤销只允许一次
    if let Ok(path) = store.journal_file(&journal.rewind_id) {
        let _ = fs::remove_file(path);
    }
    publish_files_rewound(
        state,
        &source.view.id,
        &journal.checkpoint_id,
        applied.restored,
        applied.deleted,
    );

    let mut switched = None;
    if journal.mode != "code" && switch_back {
        if let Some(source_file) = resolve_session_file(sessions_dir, &journal.source_file_path) {
            match load_session(&source_file) {
                Ok(loaded) => {
                    let state_store =
                        meow_store::session_state::SessionStateStore::new(sessions_dir);
                    let _ = state_store.remember_active_session(&source_file);
                    switched = Some((
                        loaded.view.id,
                        source_file.to_string_lossy().into_owned(),
                        session_title(&loaded.entries),
                    ));
                }
                Err(message) => return internal("undo_failed", message),
            }
        }
    }

    let mut object = Map::new();
    object.insert("restored".to_owned(), Value::from(applied.restored));
    object.insert("deleted".to_owned(), Value::from(applied.deleted));
    if let Some((id, file_path, title)) = switched {
        let mut item = Map::new();
        item.insert("id".to_owned(), Value::String(id));
        item.insert("filePath".to_owned(), Value::String(file_path));
        item.insert(
            "title".to_owned(),
            title.map(Value::String).unwrap_or(Value::Null),
        );
        object.insert("switched".to_owned(), Value::Object(item));
    }
    json_text(StatusCode::OK, Value::Object(object).to_string())
}
