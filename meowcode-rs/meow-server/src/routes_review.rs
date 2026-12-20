//! 一键审查（`POST /review/start`）。
//!
//! 对齐 `src/server/server.ts:1460-1515`：读 body → 解析 runtime → `getStatus(session.cwd)` →
//! 并行拉暂存 / 工作区两份 diff → 拼 reviewer prompt → 交给 reviewer 子 Agent。
//!
//! # 已实现 / 未实现
//!
//! - 校验分支与文案逐字节对齐：`400 no_session` / `400 not_a_repo` / `400 no_changes`，
//!   以及 `500 review_failed` 的错误码；判定顺序与 Node 相同（先会话、再仓库、再改动）。
//! - `getStatus` 的判定与 prompt 组装落在纯函数 [`plan_review`] 里：文件清单的行格式、
//!   两份 diff 的拼接与 60_000 UTF-16 码元截断都对着 Node 真实录制验过
//!   （`tests/review.rs`；录制脚本见 handoff）。
//! - **reviewer 子 Agent**：校验与拼 prompt 之后，用
//!   [`crate::task_runtime::production_for_review`] 装配 reviewer 角色，再按 Node
//!   `runtime.reviewChanges`（`runtime.ts:7093`）的形状派发一次 `task` 调用
//!   （`description: "Review changes"`、`agent_type: "reviewer"`，provider = 辅助模型
//!   （配置且可用时）或当前激活项）。成功回 `200 { ok, output }`；派发/落盘抛错回
//!   `500 review_failed`（文案 = 错误文本）。子会话落在
//!   `<sessionsDir>/subagents/<parentSessionId>/<agentId>.jsonl`。
//!
//! 已知偏差：Rust 没有常驻 runtime / 活跃子 Agent 表，这条路由与 `routes_prompt` 的
//! 会话线程不共享写者；同一会话正好有回合在跑时两边都会往同一个 `.jsonl` 追加（Node 由
//! 单 runtime 串行化）。审查面板在回合结束后调用，正常路径不触发。
//!
//! 生产装配接上后这条路由已具备切流条件；`desktop/rust-sidecar.cjs` 的路由表不在本批次
//! 改动范围，是否切换由主线程决定。
//!
//! # 会话解析
//!
//! Node 是 `resolveRuntime(body.sessionId) ?? runtime`：只认当前会话与 `backgroundRuntimes`
//! 里的会话，其余（空串、非字符串、不存在的 id）一律回落到当前 runtime。Rust 没有常驻
//! runtime，用「会话目录里同 id 的会话文件」代表后台会话（与 `routes_assets.rs` 的
//! `stream_workspace` 同一条口径）：命中就用它的 cwd，否则回落 `state.json` 指向的当前会话；
//! 当前会话也没有才是 `no_session`。
//!
//! 已知偏差：会话文件存在、但 Node 那边既不是前台也不在后台跑的 sessionId，Node 会回落到
//! 前台 cwd，Rust 会命中文件里的 cwd。审查面板传的就是当前会话 id，两条路径一致。
//!
//! # 与 Node 对齐的两处细节
//!
//! - `patch`：两份 patch 先 `filter(Boolean)` 再 `join("\n")`，最后 `slice(0, 60_000)`。
//!   截断按 UTF-16 码元（JS 字符串长度），不是字节、也不是 `char`；
//! - `files`：`[...staged, ...unstaged].slice(0, 40)`，同一路径同时出现在两组时**不**去重
//!   （Node 里是同一个对象引用，会打印两行）。
//!
//! Node 把 prompt 交给子 Agent 前还会在 `beginSubagent`（`runtime.ts:6335`）里 `.trim()`；
//! 组装层不做这件事——这里比对的是交给 `reviewChanges` 的原文。

use std::path::PathBuf;

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use meow_core::task::TaskState;
use meow_core::tools::ToolCallInput;
use meow_core::turn::{TurnHost, TurnPlan};
use meow_git::{DiffScope, GitService};
use meow_protocol::ErrorBody;
use meow_session::SessionStore;
use meow_session::json::JsString;
use serde_json::{Map, Value};

use crate::routes_session_extra::{last_setting, normalize_approval_mode};
use crate::{AppState, json_response};

/// `patch` 的截断上限（`server.ts:1485` 的 `slice(0, 60_000)`，单位是 UTF-16 码元）。
pub const REVIEW_PATCH_LIMIT: usize = 60_000;
/// `Changed files` 最多列几条（`server.ts:1487` 的 `slice(0, 40)`）。
pub const REVIEW_FILES_LIMIT: usize = 40;
/// patch 为空时喂给模型的占位文案（`server.ts:1500`）。
const NO_PATCH_FALLBACK: &str = "(binary or too large to inline; open the files)";
/// 没配置模型（或专用线程起不来）时的兜底文案：与改造前 `/review/start` 的 500 一致。
const REVIEW_UNAVAILABLE: &str = "Review is not available on the Rust server.";

/// 组装好的审查请求：prompt 是交给 reviewer 的原文，另外两个字段是它的两段素材。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewPlan {
    /// `Changed files` 段的逐行文本（最多 [`REVIEW_FILES_LIMIT`] 条）。
    pub files: Vec<String>,
    /// 送进 prompt 的补丁（已按 [`REVIEW_PATCH_LIMIT`] 截断）。
    pub patch: String,
    /// 交给 `runtime.reviewChanges` 的 prompt。
    pub prompt: String,
}

pub fn router() -> Router<AppState> {
    Router::new().route("/review/start", axum::routing::post(review_start))
}

// ---------------------------------------------------------------------------
// 纯函数层：getStatus 判定 + prompt 组装
// ---------------------------------------------------------------------------

/// `getStatus` 之后的两条拒绝分支。Node 的顺序固定：先 `!isRepo`，再两组都为空。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewBlocker {
    NotARepo,
    NoChanges,
}

/// 只读 `getStatus` 的响应体，判断该回 `not_a_repo` 还是 `no_changes`（`None` = 可以审查）。
///
/// `isRepo` 缺键 / 非布尔（例如 `getStatus` 自身失败）按非仓库处理，与 Node 的
/// `{ isRepo: false, reason }` 空态一致。
pub fn review_blocker(status: &Value) -> Option<ReviewBlocker> {
    if !status
        .get("isRepo")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return Some(ReviewBlocker::NotARepo);
    }
    let empty_group = |key: &str| {
        status
            .get(key)
            .and_then(Value::as_array)
            .is_none_or(|entries| entries.is_empty())
    };
    if empty_group("staged") && empty_group("unstaged") {
        return Some(ReviewBlocker::NoChanges);
    }
    None
}

/// `[...status.staged, ...status.unstaged].slice(0, 40).map(entry => `${path} (${index ?? worktree ?? "?"})`)`。
///
/// 传入的是 `/git/status` 的响应体（`meow_git::status_value` 的形状）：`index` / `worktree`
/// 为 `null` 的侧缺省，取另一侧；两侧都空才落到 `?`。
pub fn changed_files(status: &Value) -> Vec<String> {
    let staged = status.get("staged").and_then(Value::as_array);
    let unstaged = status.get("unstaged").and_then(Value::as_array);
    let mut files = Vec::new();
    for entry in staged
        .into_iter()
        .flatten()
        .chain(unstaged.into_iter().flatten())
        .take(REVIEW_FILES_LIMIT)
    {
        let path = entry
            .get("path")
            .and_then(Value::as_str)
            .unwrap_or_default();
        // 对应 `entry.index ?? entry.worktree ?? "?"`：null / 缺键都要继续往下找
        let state = entry
            .get("index")
            .and_then(Value::as_str)
            .or_else(|| entry.get("worktree").and_then(Value::as_str))
            .unwrap_or("?");
        files.push(format!("{path} ({state})"));
    }
    files
}

/// `[staged?.patch ?? "", worktree?.patch ?? ""].filter(Boolean).join("\n").slice(0, 60_000)`。
pub fn review_patch(staged: Option<&str>, worktree: Option<&str>) -> String {
    let mut joined = String::new();
    for patch in [staged, worktree].into_iter().flatten() {
        if patch.is_empty() {
            continue;
        }
        if !joined.is_empty() {
            joined.push('\n');
        }
        joined.push_str(patch);
    }
    slice_utf16_prefix(&joined, REVIEW_PATCH_LIMIT)
}

/// 逐字节照抄 `server.ts:1490-1501` 的 prompt 数组。
pub fn build_review_prompt(files: &[String], patch: &str) -> String {
    let files_text = files.join("\n");
    let diff_text = if patch.is_empty() {
        NO_PATCH_FALLBACK
    } else {
        patch
    };
    [
        "Review the uncommitted changes below. Read the affected files for context when needed.",
        "Report findings grouped by file: severity (critical/major/minor), file:line, the problem, and a concrete fix.",
        "Only report real defects (correctness, security, data loss, regressions). Do not restate the diff or praise the code.",
        "If nothing is wrong, say \"No blocking issues found\" and list any minor notes.",
        "",
        "Changed files:",
        &files_text,
        "",
        "Diff:",
        diff_text,
    ]
    .join("\n")
}

/// 纯函数总入口：`getStatus` 结果 + 两份 `getDiff` 结果（`None` = Node 的 `.catch(() => null)`）。
pub fn plan_review(
    status: &Value,
    staged_diff: Option<&Value>,
    worktree_diff: Option<&Value>,
) -> ReviewPlan {
    let files = changed_files(status);
    let staged_patch = staged_diff
        .and_then(|diff| diff.get("patch"))
        .and_then(Value::as_str);
    let worktree_patch = worktree_diff
        .and_then(|diff| diff.get("patch"))
        .and_then(Value::as_str);
    let patch = review_patch(staged_patch, worktree_patch);
    let prompt = build_review_prompt(&files, &patch);
    ReviewPlan {
        files,
        patch,
        prompt,
    }
}

/// JS `String.prototype.slice(0, limit)` 的前缀版本：按 UTF-16 码元计数。
///
/// 切点落在代理对中间时，JS 保留一个孤立的高位代理；Rust 的 `String` 不能存孤立代理项，
/// 这里放一个 U+FFFD（Node 把它按 UTF-8 编码出去同样是 U+FFFD），长度与 JS 保持一致。
fn slice_utf16_prefix(text: &str, limit: usize) -> String {
    if limit == 0 {
        return String::new();
    }
    let mut units = 0usize;
    for (index, ch) in text.char_indices() {
        let width = ch.len_utf16();
        if units + width > limit {
            let mut cut = String::with_capacity(index + 3);
            cut.push_str(&text[..index]);
            cut.push('\u{FFFD}');
            return cut;
        }
        units += width;
        if units == limit {
            return text[..index + ch.len_utf8()].to_owned();
        }
    }
    text.to_owned()
}

// ---------------------------------------------------------------------------
// 路由层
// ---------------------------------------------------------------------------

fn error(status: StatusCode, code: &str, message: impl Into<String>) -> Response {
    json_response(status, &ErrorBody::new(code, message))
}

fn invalid_request(message: impl Into<String>) -> Response {
    error(StatusCode::BAD_REQUEST, "invalid_request", message)
}

/// 注意状态码是 400（`server.ts:1466`），不是其它会话路由常用的 404。
fn no_session() -> Response {
    error(StatusCode::BAD_REQUEST, "no_session", "No active session.")
}

fn not_a_repo() -> Response {
    error(
        StatusCode::BAD_REQUEST,
        "not_a_repo",
        "The workspace is not a git repository.",
    )
}

fn no_changes() -> Response {
    error(
        StatusCode::BAD_REQUEST,
        "no_changes",
        "There are no uncommitted changes to review.",
    )
}

/// `readJsonBody`：空 body 当 `{}`。
///
/// 非法 JSON 在 Node 里会抛到最外层 catch，回 `400 invalid_request` + V8 的 parse 文案；
/// 这里给稳定文案。body 是字面量 `null` 时 Node 读 `body.sessionId` 会抛 TypeError
/// （同样落到 400 invalid_request），文案是 V8 的固定句式。
fn parse_body(body: &Bytes) -> Result<Value, Response> {
    if body.is_empty() {
        return Ok(Value::Object(Map::new()));
    }
    match serde_json::from_slice(body) {
        Ok(Value::Null) => Err(invalid_request(
            "Cannot read properties of null (reading 'sessionId')",
        )),
        Ok(value) => Ok(value),
        Err(_) => Err(invalid_request("Invalid JSON body.")),
    }
}

/// `resolveRuntime(body.sessionId) ?? runtime` 的会话文件与 cwd。
///
/// 非空字符串 sessionId 命中会话目录里的会话文件就用它（代表后台 runtime），其余一律
/// 回落 `state.json` 指向的当前会话。`body.sessionId` 不做 trim：Node 是拿原值去
/// `===` / `Map.get`，带空格的 id 同样只会回落。
struct ReviewTarget {
    cwd: String,
    path: PathBuf,
}

async fn review_target(state: &AppState, session_id: Option<&str>) -> Option<ReviewTarget> {
    let catalog = state.inner.catalog.clone();
    let sessions_dir = catalog.sessions_dir().to_path_buf();
    let session_id = session_id.map(ToOwned::to_owned);
    tokio::task::spawn_blocking(move || {
        if let Some(id) = session_id.as_deref() {
            if let Some(summary) = catalog
                .list_sessions()
                .into_iter()
                .find(|session| session.id == id)
            {
                return Some(ReviewTarget {
                    cwd: summary.cwd,
                    path: PathBuf::from(summary.file_path),
                });
            }
        }
        // `runtime.current?.cwd`：不带上 `/git/*` 用的「最近会话」回落
        let path = meow_store::history::current_session_file(&sessions_dir)?;
        let cwd = meow_store::current_cwd(&sessions_dir)?;
        Some(ReviewTarget { cwd, path })
    })
    .await
    .ok()
    .flatten()
}

/// 校验 + 收集改动 + 拼 prompt；错误分支与 Node 的顺序一致。
///
/// 公开给集成测试用：校验通过后返回的 [`ReviewPlan`] 就是 Node 交给 reviewer 的 prompt。
pub async fn review_plan(state: &AppState, body: &Value) -> Result<ReviewPlan, Response> {
    let session_id = body
        .get("sessionId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty());
    let target = review_target(state, session_id)
        .await
        .ok_or_else(no_session)?;
    plan_for_target(&target.cwd).await
}

/// `getStatus` → 两份 `getDiff` → [`plan_review`]。
async fn plan_for_target(cwd: &str) -> Result<ReviewPlan, Response> {
    // `getStatus` 自己会吞异常并回 `isRepo:false`；spawn 失败也按非仓库处理
    let status_cwd = cwd.to_owned();
    let status = tokio::task::spawn_blocking(move || GitService::new(status_cwd).status())
        .await
        .unwrap_or_else(|_| Value::Object(Map::new()));
    match review_blocker(&status) {
        Some(ReviewBlocker::NotARepo) => return Err(not_a_repo()),
        Some(ReviewBlocker::NoChanges) => return Err(no_changes()),
        None => {}
    }

    // Node 的 `Promise.all([...index, ...worktree])` 各自 `.catch(() => null)`
    let index_cwd = cwd.to_owned();
    let worktree_cwd = cwd.to_owned();
    let index = tokio::task::spawn_blocking(move || {
        GitService::new(index_cwd)
            .diff(None, DiffScope::Index, None)
            .ok()
    });
    let worktree = tokio::task::spawn_blocking(move || {
        GitService::new(worktree_cwd)
            .diff(None, DiffScope::Worktree, None)
            .ok()
    });
    let (index, worktree) = tokio::join!(index, worktree);

    Ok(plan_review(
        &status,
        index.ok().flatten().as_ref(),
        worktree.ok().flatten().as_ref(),
    ))
}

/// `POST /review/start { sessionId? }`。
pub async fn review_start(State(state): State<AppState>, body: Bytes) -> Response {
    let body = match parse_body(&body) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let session_id = body
        .get("sessionId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty());
    let Some(target) = review_target(&state, session_id).await else {
        return no_session();
    };
    let plan = match plan_for_target(&target.cwd).await {
        Ok(plan) => plan,
        Err(response) => return response,
    };
    // `SessionStore` 是 `!Send`：reviewer 的会话 / 回合必须放在专用线程上跑，
    // 结果经 oneshot 回传（与 `routes_session_compact` / 回合线程同构）。
    let (sender, receiver) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let runtime = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(runtime) => runtime,
            Err(_) => {
                let _ = sender.send(error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "review_failed",
                    REVIEW_UNAVAILABLE,
                ));
                return;
            }
        };
        let _ = sender.send(runtime.block_on(review_dispatch(state, target, plan)));
    });
    receiver.await.unwrap_or_else(|_| {
        error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "review_failed",
            REVIEW_UNAVAILABLE,
        )
    })
}

/// `runtime.reviewChanges(prompt)`（`runtime.ts:7093`）的 Rust 版：
/// 用 reviewer 角色派发一次 `task` 调用，回 Node 的 `{ ok, output }`。
async fn review_dispatch(state: AppState, target: ReviewTarget, plan: ReviewPlan) -> Response {
    let mut store = match SessionStore::load(&target.path) {
        Ok(store) => store,
        // `reviewChanges` 里 `this.currentSession` 为空时抛 "No active session."
        Err(_) => {
            return error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "review_failed",
                "No active session.",
            );
        }
    };
    // 没有可用 provider 时子 Agent 起不来：与改造前的 500 文案保持一致
    // （测试环境不配置 `MEOWCODE_PROVIDERS`，这条分支仍走 `Review is not available...`）。
    // 目标会话记住的模型优先（Node 调的是 target runtime 的 reviewChanges）。
    let Some(provider) = crate::routes_prompt::provider_for_entries(store.entries()) else {
        return error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "review_failed",
            REVIEW_UNAVAILABLE,
        );
    };
    let sessions_dir = target
        .path
        .parent()
        .map(|parent| parent.to_path_buf())
        .unwrap_or_default();
    let runtime =
        crate::task_runtime::production_for_review(&store, &sessions_dir, provider.clone());
    let config = runtime.config.clone();
    let approval_mode = normalize_approval_mode(
        last_setting(store.entries(), "approvalMode")
            .and_then(|value| value.as_string().map(JsString::to_string_lossy)),
    );
    let runner_mode = runtime
        .roles
        .get("reviewer")
        .map(|role| role.approval_mode.clone())
        .unwrap_or_else(|| "read-only".to_owned());
    let session_id = store.id().unwrap_or_default();

    let context_usage_cell: crate::turn_host::ContextUsageCell =
        std::sync::Arc::new(std::sync::Mutex::new(None));
    let manual_compaction = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut host = match state.turn_host() {
        Ok(host) => host
            .with_task_runtime(runtime)
            .with_workspace(&target.cwd)
            .with_trace_id(config.trace_id.clone())
            .with_session_id(&session_id)
            .with_context_usage_cell(context_usage_cell.clone())
            .with_manual_compaction_cell(manual_compaction.clone()),
        Err(host_error) => {
            return error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "review_failed",
                host_error.to_string(),
            );
        }
    };
    host.set_hook_modes(&approval_mode, &crate::routes_prompt::chat_mode(&store));
    let runner = host
        .runner(&target.cwd, &runner_mode)
        .with_web_provider(&provider, Some(&plan.prompt))
        .with_session_id(&session_id)
        .with_vision(crate::provider_registry::accepts_images(Some(&provider)))
        .with_pdf_documents(crate::provider_registry::accepts_pdf(Some(&provider)))
        .with_session_search(sessions_dir.clone(), Some(session_id.clone()))
        .with_context_usage_cell(context_usage_cell.clone())
        .with_context_compaction_request(manual_compaction.clone())
        .with_remote_jobs_if_configured();

    // Node `reviewChanges` 用 `randomUUID()` 造一条合成 tool call：
    // `{ description: "Review changes", prompt, agent_type: "reviewer" }`
    // （配置了辅助模型时再带 `provider`）。
    let call_id = host.next_uuid();
    let mut arguments = Map::new();
    arguments.insert("description".to_owned(), Value::from("Review changes"));
    arguments.insert("prompt".to_owned(), Value::from(plan.prompt));
    arguments.insert("agent_type".to_owned(), Value::from("reviewer"));
    if let Some(aux) = crate::runtime_settings::RuntimeSettings::shared().aux_provider() {
        // Node 的 `auxProvider()`：id 命中且 `enabled !== false` 才把它写进参数。
        let available = crate::provider_registry::providers()
            .iter()
            .any(|provider| {
                provider.get("id").and_then(Value::as_str) == Some(aux.as_str())
                    && provider.get("enabled").and_then(Value::as_bool) != Some(false)
            });
        if available {
            arguments.insert("provider".to_owned(), Value::from(aux));
        }
    }
    let call = ToolCallInput {
        id: call_id.clone(),
        name: "task".to_owned(),
        arguments: Value::Object(arguments).to_string(),
    };
    let turn_plan = TurnPlan {
        session_id,
        // `run_task_call` 不读父回合的 turn id；复用 call id，避免多消耗一个 id。
        turn_id: call_id,
        queue_id: None,
        text: String::new(),
        provider,
        messages: Vec::new(),
        tools: Vec::new(),
        approval_mode,
        workspace: Some(target.cwd),
        images: Vec::new(),
        documents: Vec::new(),
    };
    let mut task_state = TaskState {
        profile_name: config.profile_name.clone(),
        max_foreground: config.max_foreground,
        live_foreground: 0,
        live_background: 0,
        starting: 0,
        started_this_turn: 0,
        budget: config.budget,
        task_tool_enabled: config.depth < config.max_depth && config.budget > 0,
        allowed_roles: config.allowed_roles.clone(),
    };
    let mut log = meow_core::SessionLog::new(&mut store);
    let outcome = meow_core::turn::run_task_call(
        &mut host,
        &mut log,
        &runner,
        &turn_plan,
        &config,
        &mut task_state,
        &call,
        false,
    )
    .await
    .map(meow_core::turn::TaskCallOutcome::into_done);
    let _ = log.flush();
    match outcome {
        Ok(result) => json_response(
            StatusCode::OK,
            &serde_json::json!({ "ok": result.ok, "output": result.output }),
        ),
        // Node：`error instanceof Error ? error.message : String(error)`
        Err(message) => error(StatusCode::INTERNAL_SERVER_ERROR, "review_failed", message),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Node 服务端真实录制（临时仓库：a.txt 先暂存一版、再改一版，外加一个未跟踪文件）。
    /// 交给 `runtime.reviewChanges` 的 prompt 末尾还有一个 `\n`（worktree diff 自带），
    /// 子 Agent 侧 `.trim()` 之后才是下面这段。
    const RECORDED_PROMPT: &str = concat!(
        "Review the uncommitted changes below. Read the affected files for context when needed.\n",
        "Report findings grouped by file: severity (critical/major/minor), file:line, the problem, and a concrete fix.\n",
        "Only report real defects (correctness, security, data loss, regressions). Do not restate the diff or praise the code.\n",
        "If nothing is wrong, say \"No blocking issues found\" and list any minor notes.\n",
        "\n",
        "Changed files:\n",
        "a.txt (modified)\n",
        "a.txt (modified)\n",
        "new file.txt (untracked)\n",
        "\n",
        "Diff:\n",
        "diff --git a/a.txt b/a.txt\n",
        "index 5626abf..814f4a4 100644\n",
        "--- a/a.txt\n",
        "+++ b/a.txt\n",
        "@@ -1 +1,2 @@\n",
        " one\n",
        "+two\n",
        "\n",
        "diff --git a/a.txt b/a.txt\n",
        "index 814f4a4..4cb29ea 100644\n",
        "--- a/a.txt\n",
        "+++ b/a.txt\n",
        "@@ -1,2 +1,3 @@\n",
        " one\n",
        " two\n",
        "+three",
    );

    fn recorded_status() -> Value {
        json!({
            "isRepo": true,
            "staged": [
                { "path": "a.txt", "index": "modified", "worktree": "modified" }
            ],
            "unstaged": [
                { "path": "a.txt", "index": "modified", "worktree": "modified" },
                { "path": "new file.txt", "index": null, "worktree": "untracked" }
            ]
        })
    }

    fn recorded_staged_patch() -> &'static str {
        concat!(
            "diff --git a/a.txt b/a.txt\n",
            "index 5626abf..814f4a4 100644\n",
            "--- a/a.txt\n",
            "+++ b/a.txt\n",
            "@@ -1 +1,2 @@\n",
            " one\n",
            "+two\n",
        )
    }

    fn recorded_worktree_patch() -> &'static str {
        concat!(
            "diff --git a/a.txt b/a.txt\n",
            "index 814f4a4..4cb29ea 100644\n",
            "--- a/a.txt\n",
            "+++ b/a.txt\n",
            "@@ -1,2 +1,3 @@\n",
            " one\n",
            " two\n",
            "+three\n",
        )
    }

    #[test]
    fn prompt_matches_the_node_recording() {
        let staged = json!({ "patch": recorded_staged_patch() });
        let worktree = json!({ "patch": recorded_worktree_patch() });
        let plan = plan_review(&recorded_status(), Some(&staged), Some(&worktree));
        assert_eq!(
            plan.files,
            vec![
                "a.txt (modified)",
                "a.txt (modified)",
                "new file.txt (untracked)",
            ]
        );
        // 末尾的换行来自 worktree patch；子 Agent 侧 trim 后与录制逐字节相同
        assert!(plan.prompt.ends_with("+three\n"));
        assert_eq!(meow_store::js::trim_js(&plan.prompt), RECORDED_PROMPT);
    }

    #[test]
    fn blocker_follows_the_node_order() {
        // 非仓库优先：即使两组里有条目也先回 not_a_repo
        assert_eq!(
            review_blocker(&json!({
                "isRepo": false,
                "staged": [{ "path": "x" }],
                "unstaged": [{ "path": "y" }]
            })),
            Some(ReviewBlocker::NotARepo)
        );
        // 缺键 / 非布尔按空态处理（spawn 失败时就是这个形状）
        assert_eq!(review_blocker(&json!({})), Some(ReviewBlocker::NotARepo));
        assert_eq!(
            review_blocker(&json!({ "isRepo": true, "staged": [], "unstaged": [] })),
            Some(ReviewBlocker::NoChanges)
        );
        assert_eq!(
            review_blocker(&json!({
                "isRepo": true,
                "staged": [],
                "unstaged": [{ "path": "x", "worktree": "untracked" }]
            })),
            None
        );
    }

    #[test]
    fn missing_or_failed_diffs_become_empty_patches() {
        let plan = plan_review(&recorded_status(), None, None);
        assert_eq!(plan.patch, "");
        assert!(
            plan.prompt
                .ends_with("Diff:\n(binary or too large to inline; open the files)")
        );
    }

    #[test]
    fn entries_without_a_side_status_fall_back_to_the_other_side_then_question_mark() {
        let status = json!({
            "staged": [{ "path": "staged.txt", "index": "added", "worktree": null }],
            // 两列都缺（Node 里 Object.assign 出来的对象总有键，但解析器缺字段时同样要落 "?"）
            "unstaged": [{ "path": "unknown.txt", "index": null, "worktree": null }]
        });
        assert_eq!(
            changed_files(&status),
            vec!["staged.txt (added)", "unknown.txt (?)"]
        );
    }

    #[test]
    fn files_stop_after_forty_across_both_groups() {
        let staged: Vec<Value> = (0..25)
            .map(|index| json!({ "path": format!("s{index}.rs"), "index": "modified" }))
            .collect();
        let unstaged: Vec<Value> = (0..25)
            .map(|index| json!({ "path": format!("u{index}.rs"), "worktree": "modified" }))
            .collect();
        let files = changed_files(&json!({ "staged": staged, "unstaged": unstaged }));
        assert_eq!(files.len(), 40);
        assert_eq!(files[24], "s24.rs (modified)");
        assert_eq!(files[25], "u0.rs (modified)");
        assert_eq!(files[39], "u14.rs (modified)");
    }

    #[test]
    fn patch_sides_join_with_exactly_one_newline_and_empty_sides_are_skipped() {
        assert_eq!(review_patch(None, None), "");
        assert_eq!(review_patch(Some(""), Some("")), "");
        assert_eq!(review_patch(Some("S"), None), "S");
        assert_eq!(review_patch(None, Some("W")), "W");
        assert_eq!(review_patch(Some(""), Some("W")), "W");
        assert_eq!(review_patch(Some("S"), Some("")), "S");
        assert_eq!(review_patch(Some("S"), Some("W")), "S\nW");
    }

    #[test]
    fn patch_is_truncated_at_sixty_thousand_utf16_units() {
        let staged = "a".repeat(30_000);
        let worktree = "b".repeat(30_001);
        let patch = review_patch(Some(&staged), Some(&worktree));
        // 30000 + 1（join 的换行）+ 30001 = 60002，截到 60000 时只剩 29999 个 b
        assert_eq!(meow_store::js::utf16_len(&patch), REVIEW_PATCH_LIMIT);
        assert_eq!(patch.len(), REVIEW_PATCH_LIMIT);
        assert!(patch.starts_with(staged.as_str()));
        assert_eq!(patch.strip_prefix(staged.as_str()).unwrap().len(), 30_000);
    }

    #[test]
    fn an_emoji_straddling_the_limit_becomes_a_replacement_char() {
        let text = format!("{}{}", "a".repeat(REVIEW_PATCH_LIMIT - 1), "😀");
        let cut = slice_utf16_prefix(&text, REVIEW_PATCH_LIMIT);
        assert_eq!(meow_store::js::utf16_len(&cut), REVIEW_PATCH_LIMIT);
        assert!(cut.ends_with('\u{FFFD}'));
    }

    #[test]
    fn a_complete_emoji_at_the_limit_is_kept() {
        let text = format!("{}{}", "a".repeat(REVIEW_PATCH_LIMIT - 2), "😀");
        assert_eq!(slice_utf16_prefix(&text, REVIEW_PATCH_LIMIT), text);
    }

    #[test]
    fn the_prompt_template_is_byte_exact() {
        let prompt = build_review_prompt(&["a.rs (modified)".to_owned()], "DIFF");
        assert_eq!(
            prompt,
            concat!(
                "Review the uncommitted changes below. Read the affected files for context when needed.\n",
                "Report findings grouped by file: severity (critical/major/minor), file:line, the problem, and a concrete fix.\n",
                "Only report real defects (correctness, security, data loss, regressions). Do not restate the diff or praise the code.\n",
                "If nothing is wrong, say \"No blocking issues found\" and list any minor notes.\n",
                "\n",
                "Changed files:\n",
                "a.rs (modified)\n",
                "\n",
                "Diff:\n",
                "DIFF",
            )
        );
    }
}
