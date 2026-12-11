//! Git 路由（`/git/*`）：工作区固定取当前会话的 cwd（`meow_store::active_cwd`，含 Node 启动回落）。
//!
//! 对齐 `src/server/server.ts` 的 14 条路由（`/git/commit-message` 明确不迁：它要调
//! `runtime.generateCommitMessage`，属于回合循环那一档）。错误码 → HTTP 状态照抄
//! `GIT_ERROR_STATUS`：
//!
//! | 错误码 | 状态 |
//! |---|---|
//! | `invalid_path` / `too_many_paths` | 400 |
//! | `not_a_repo` / `dirty_worktree` / `identity_missing` / `auth_required` / `network_error` / `no_upstream` / `branch_exists` | 409 |
//! | `git_unavailable` | 503 |
//! | `timeout` | 504 |
//! | `git_failed` | 500 |
//!
//! # 钩子
//!
//! 写操作**成功后**恰好发一帧 `git_changed`（Node 原本直接 `broadcast({type:"git_changed"})`）；
//! 读路由不发，失败零帧。顺序与 Node 一致：写成功 → 发帧 → 回响应。
//!
//! # 执行模型
//!
//! meow-git 是同步阻塞的（spawn 子进程 + 等它结束），统一放进 `spawn_blocking`，
//! 不占 tokio 的 worker 线程。

use axum::Router;
use axum::body::Bytes;
use axum::extract::{RawQuery, State};
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::{get, post};
use meow_git::{DiffScope, GitError, GitErrorCode, GitService, ResolveSide};
use meow_protocol::ErrorBody;
use meow_store::js::trim_js;
use serde_json::Value;

use crate::hooks::{self, HookKind};
use crate::{AppState, json_response};

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/git/status", get(git_status))
        .route("/git/diff", get(git_diff))
        .route("/git/stage", post(git_stage))
        .route("/git/unstage", post(git_unstage))
        .route("/git/discard", post(git_discard))
        .route("/git/commit", get(git_commit_detail).post(git_commit))
        .route("/git/branches", get(git_branches))
        .route("/git/branches/switch", post(git_branch_switch))
        .route("/git/branches/create", post(git_branch_create))
        .route("/git/log", get(git_log))
        .route("/git/pull", post(git_pull))
        .route("/git/push", post(git_push))
        .route("/git/resolve", post(git_resolve))
}

// ---------------------------------------------------------------------------
// 公共小工具
// ---------------------------------------------------------------------------

/// `runtime.current?.cwd`：没有活动会话时所有 git 路由都回 404。
fn active_workspace(state: &AppState) -> Option<String> {
    meow_store::active_cwd(state.inner.catalog.sessions_dir(), &state.inner.workspace)
}

async fn run_blocking<T, F>(work: F) -> Result<T, GitError>
where
    F: FnOnce() -> Result<T, GitError> + Send + 'static,
    T: Send + 'static,
{
    match tokio::task::spawn_blocking(work).await {
        Ok(result) => result,
        // 线程池 panic：按 git 失败回 500，不把进程带崩
        Err(error) => Err(GitError::new(
            GitErrorCode::GitFailed,
            format!("git worker failed: {error}"),
        )),
    }
}

fn no_session() -> Response {
    json_response(
        StatusCode::NOT_FOUND,
        &ErrorBody::new("no_session", "No active session."),
    )
}

fn invalid_request(message: &str) -> Response {
    json_response(
        StatusCode::BAD_REQUEST,
        &ErrorBody::new("invalid_request", message),
    )
}

/// `GIT_ERROR_STATUS`：参数类 400，业务冲突类 409，超时 504，git 缺失 503。
fn status_for(code: GitErrorCode) -> StatusCode {
    match code {
        GitErrorCode::InvalidPath | GitErrorCode::TooManyPaths => StatusCode::BAD_REQUEST,
        GitErrorCode::NotARepo
        | GitErrorCode::DirtyWorktree
        | GitErrorCode::IdentityMissing
        | GitErrorCode::AuthRequired
        | GitErrorCode::NetworkError
        | GitErrorCode::NoUpstream
        | GitErrorCode::BranchExists => StatusCode::CONFLICT,
        GitErrorCode::GitUnavailable => StatusCode::SERVICE_UNAVAILABLE,
        GitErrorCode::Timeout => StatusCode::GATEWAY_TIMEOUT,
        GitErrorCode::GitFailed => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

fn send_git_error(error: &GitError) -> Response {
    json_response(
        status_for(error.code),
        &ErrorBody::new(error.code.as_str(), error.message.clone()),
    )
}

/// `readJsonBody`：空 body 回 `{}`。非法 JSON 在 Node 里会抛异常并被 `sendGitError`
/// 包成 500 `git_failed`——V8 的 JSON.parse 文案无法逐字复刻，这里给稳定文案。
fn parse_body(body: &Bytes) -> Result<Value, Response> {
    if body.is_empty() {
        return Ok(Value::Object(serde_json::Map::new()));
    }
    serde_json::from_slice(body).map_err(|_| {
        json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            &ErrorBody::new("git_failed", "Request body is not valid JSON."),
        )
    })
}

fn query_pairs(raw: Option<String>) -> Vec<(String, String)> {
    let Some(raw) = raw else {
        return Vec::new();
    };
    raw.split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| match pair.split_once('=') {
            Some((key, value)) => (percent_decode(key), percent_decode(value)),
            None => (percent_decode(pair), String::new()),
        })
        .collect()
}

/// `URLSearchParams.get`：同名参数取第一个。
fn query_get<'a>(pairs: &'a [(String, String)], key: &str) -> Option<&'a str> {
    pairs
        .iter()
        .find(|(name, _)| name == key)
        .map(|(_, value)| value.as_str())
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// `URLSearchParams` 的解码：`+` 当空格，`%XX` 按字节还原，非法序列原样保留。
fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'+' => {
                out.push(b' ');
                index += 1;
            }
            b'%' if index + 2 < bytes.len() => {
                let (Some(high), Some(low)) =
                    (hex_value(bytes[index + 1]), hex_value(bytes[index + 2]))
                else {
                    out.push(b'%');
                    index += 1;
                    continue;
                };
                out.push(high * 16 + low);
                index += 3;
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// JS 的 `Number(string)`：空串是 0，非法是 NaN，`Infinity` 与 0x/0b/0o 都认。
fn js_number(text: &str) -> f64 {
    let trimmed = trim_js(text);
    if trimmed.is_empty() {
        return 0.0;
    }
    let (sign, body) = match trimmed.strip_prefix('-') {
        Some(rest) => (-1.0, rest),
        None => (1.0, trimmed.strip_prefix('+').unwrap_or(trimmed)),
    };
    if body.eq_ignore_ascii_case("infinity") {
        return sign * f64::INFINITY;
    }
    let bytes = body.as_bytes();
    for (prefix, radix) in [("0x", 16_u32), ("0b", 2), ("0o", 8)] {
        if bytes.len() > 2 && bytes[..2].eq_ignore_ascii_case(prefix.as_bytes()) {
            return match u64::from_str_radix(&body[2..], radix) {
                Ok(value) => sign * value as f64,
                Err(_) => f64::NAN,
            };
        }
    }
    if !body
        .bytes()
        .all(|byte| byte.is_ascii_digit() || matches!(byte, b'.' | b'e' | b'E' | b'+' | b'-'))
    {
        return f64::NAN;
    }
    match body.parse::<f64>() {
        Ok(value) => sign * value,
        Err(_) => f64::NAN,
    }
}

// ---------------------------------------------------------------------------
// GET /git/status
// ---------------------------------------------------------------------------

pub async fn git_status(State(state): State<AppState>) -> Response {
    let Some(workspace) = active_workspace(&state) else {
        return no_session();
    };
    let result =
        run_blocking(move || Ok::<Value, GitError>(GitService::new(workspace).status())).await;
    match result {
        Ok(value) => json_response(StatusCode::OK, &value),
        Err(error) => send_git_error(&error),
    }
}

// ---------------------------------------------------------------------------
// GET /git/diff
// ---------------------------------------------------------------------------

pub async fn git_diff(State(state): State<AppState>, RawQuery(query): RawQuery) -> Response {
    let Some(workspace) = active_workspace(&state) else {
        return no_session();
    };
    let pairs = query_pairs(query);
    let scope_text = query_get(&pairs, "scope").unwrap_or("worktree").to_owned();
    let scope = match scope_text.as_str() {
        "worktree" => DiffScope::Worktree,
        "index" => DiffScope::Index,
        "commit" => DiffScope::Commit,
        _ => return invalid_request("scope must be worktree / index / commit."),
    };
    // 空串 path 视为没传（Node 里的 `...(filePath ? {path} : {})`）
    let path = query_get(&pairs, "path")
        .filter(|path| !path.is_empty())
        .map(str::to_owned);
    let sha =
        (scope == DiffScope::Commit).then(|| query_get(&pairs, "sha").unwrap_or("").to_owned());

    let result = run_blocking(move || {
        GitService::new(workspace).diff(path.as_deref(), scope, sha.as_deref())
    })
    .await;
    match result {
        Ok(value) => json_response(StatusCode::OK, &value),
        Err(error) => send_git_error(&error),
    }
}

// ---------------------------------------------------------------------------
// POST /git/stage
// ---------------------------------------------------------------------------

pub async fn git_stage(State(state): State<AppState>, body: Bytes) -> Response {
    let Some(workspace) = active_workspace(&state) else {
        return no_session();
    };
    let body = match parse_body(&body) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let all = body.get("all").and_then(Value::as_bool) == Some(true);
    let paths = body.get("paths").cloned().unwrap_or(Value::Null);

    let result = run_blocking(move || {
        let service = GitService::new(workspace);
        if all {
            service.stage_all()
        } else {
            service.stage(&paths)
        }
    })
    .await;
    write_result(result)
}

// ---------------------------------------------------------------------------
// POST /git/unstage
// ---------------------------------------------------------------------------

pub async fn git_unstage(State(state): State<AppState>, body: Bytes) -> Response {
    let Some(workspace) = active_workspace(&state) else {
        return no_session();
    };
    let body = match parse_body(&body) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let all = body.get("all").and_then(Value::as_bool) == Some(true);
    let paths = body.get("paths").cloned().unwrap_or(Value::Null);

    let result = run_blocking(move || {
        let service = GitService::new(workspace);
        if all {
            service.unstage_all()
        } else {
            service.unstage(&paths)
        }
    })
    .await;
    write_result(result)
}

// ---------------------------------------------------------------------------
// POST /git/discard
// ---------------------------------------------------------------------------

pub async fn git_discard(State(state): State<AppState>, body: Bytes) -> Response {
    let Some(workspace) = active_workspace(&state) else {
        return no_session();
    };
    let body = match parse_body(&body) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let paths = body.get("paths").cloned().unwrap_or(Value::Null);

    let result = run_blocking(move || GitService::new(workspace).discard(&paths)).await;
    match result {
        Ok(discarded) => {
            hooks::notify(HookKind::GitChanged);
            json_response(
                StatusCode::OK,
                &serde_json::json!({ "ok": true, "discarded": discarded }),
            )
        }
        Err(error) => send_git_error(&error),
    }
}

// ---------------------------------------------------------------------------
// POST /git/commit
// ---------------------------------------------------------------------------

pub async fn git_commit(State(state): State<AppState>, body: Bytes) -> Response {
    let Some(workspace) = active_workspace(&state) else {
        return no_session();
    };
    let body = match parse_body(&body) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let Some(message) = body
        .get("message")
        .and_then(Value::as_str)
        .map(str::to_owned)
    else {
        return invalid_request("message must be a string.");
    };

    let result = run_blocking(move || GitService::new(workspace).commit(&message)).await;
    match result {
        Ok(created) => {
            hooks::notify(HookKind::GitChanged);
            json_response(StatusCode::OK, &created)
        }
        Err(error) => send_git_error(&error),
    }
}

// ---------------------------------------------------------------------------
// GET /git/commit（提交详情）
// ---------------------------------------------------------------------------

pub async fn git_commit_detail(
    State(state): State<AppState>,
    RawQuery(query): RawQuery,
) -> Response {
    let Some(workspace) = active_workspace(&state) else {
        return no_session();
    };
    let pairs = query_pairs(query);
    let sha = trim_js(query_get(&pairs, "sha").unwrap_or("")).to_owned();
    if sha.is_empty() {
        return invalid_request("sha is required.");
    }

    let result = run_blocking(move || GitService::new(workspace).show_commit(&sha)).await;
    match result {
        Ok(value) => json_response(StatusCode::OK, &value),
        Err(error) => send_git_error(&error),
    }
}

// ---------------------------------------------------------------------------
// GET /git/branches
// ---------------------------------------------------------------------------

pub async fn git_branches(State(state): State<AppState>) -> Response {
    let Some(workspace) = active_workspace(&state) else {
        return no_session();
    };
    let result = run_blocking(move || GitService::new(workspace).branches()).await;
    match result {
        Ok(value) => json_response(StatusCode::OK, &value),
        Err(error) => send_git_error(&error),
    }
}

// ---------------------------------------------------------------------------
// POST /git/branches/switch
// ---------------------------------------------------------------------------

pub async fn git_branch_switch(State(state): State<AppState>, body: Bytes) -> Response {
    let Some(workspace) = active_workspace(&state) else {
        return no_session();
    };
    let body = match parse_body(&body) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let Some(name) = body
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| !trim_js(name).is_empty())
        .map(str::to_owned)
    else {
        return invalid_request("name must be a non-empty string.");
    };
    // Node 只认严格的 `=== true`
    let force = body.get("force").and_then(Value::as_bool) == Some(true);
    let stash = body.get("stash").and_then(Value::as_bool) == Some(true);

    let result =
        run_blocking(move || GitService::new(workspace).switch_branch(&name, force, stash)).await;
    match result {
        Ok(branch) => {
            hooks::notify(HookKind::GitChanged);
            json_response(StatusCode::OK, &serde_json::json!({ "branch": branch }))
        }
        Err(error) => send_git_error(&error),
    }
}

// ---------------------------------------------------------------------------
// POST /git/branches/create
// ---------------------------------------------------------------------------

pub async fn git_branch_create(State(state): State<AppState>, body: Bytes) -> Response {
    let Some(workspace) = active_workspace(&state) else {
        return no_session();
    };
    let body = match parse_body(&body) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let Some(name) = body
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| !trim_js(name).is_empty())
        .map(str::to_owned)
    else {
        return invalid_request("name must be a non-empty string.");
    };
    // startPoint 只在 string 时传（Node 的 `typeof body.startPoint === "string" ? ... : undefined`）
    let start_point = body
        .get("startPoint")
        .and_then(Value::as_str)
        .map(str::to_owned);

    let result = run_blocking(move || {
        GitService::new(workspace).create_branch(&name, start_point.as_deref())
    })
    .await;
    match result {
        Ok(branch) => {
            hooks::notify(HookKind::GitChanged);
            json_response(StatusCode::OK, &serde_json::json!({ "branch": branch }))
        }
        Err(error) => send_git_error(&error),
    }
}

// ---------------------------------------------------------------------------
// GET /git/log
// ---------------------------------------------------------------------------

pub async fn git_log(State(state): State<AppState>, RawQuery(query): RawQuery) -> Response {
    let Some(workspace) = active_workspace(&state) else {
        return no_session();
    };
    let pairs = query_pairs(query);
    let limit = js_number(query_get(&pairs, "limit").unwrap_or("50"));
    let skip = js_number(query_get(&pairs, "skip").unwrap_or("0"));
    let limit = if limit.is_finite() { limit } else { 50.0 };
    let skip = if skip.is_finite() { skip } else { 0.0 };

    let result = run_blocking(move || GitService::new(workspace).log(limit, skip)).await;
    match result {
        Ok(value) => json_response(StatusCode::OK, &value),
        Err(error) => send_git_error(&error),
    }
}

// ---------------------------------------------------------------------------
// POST /git/pull
// ---------------------------------------------------------------------------

pub async fn git_pull(State(state): State<AppState>) -> Response {
    let Some(workspace) = active_workspace(&state) else {
        return no_session();
    };
    let result = run_blocking(move || GitService::new(workspace).pull()).await;
    match result {
        Ok(summary) => {
            hooks::notify(HookKind::GitChanged);
            json_response(
                StatusCode::OK,
                &serde_json::json!({ "ok": true, "summary": summary }),
            )
        }
        Err(error) => send_git_error(&error),
    }
}

// ---------------------------------------------------------------------------
// POST /git/push
// ---------------------------------------------------------------------------

pub async fn git_push(State(state): State<AppState>, body: Bytes) -> Response {
    let Some(workspace) = active_workspace(&state) else {
        return no_session();
    };
    let body = match parse_body(&body) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let force = body.get("force").and_then(Value::as_bool) == Some(true);

    let result = run_blocking(move || GitService::new(workspace).push(force)).await;
    match result {
        Ok(summary) => {
            hooks::notify(HookKind::GitChanged);
            json_response(
                StatusCode::OK,
                &serde_json::json!({ "ok": true, "summary": summary }),
            )
        }
        Err(error) => send_git_error(&error),
    }
}

// ---------------------------------------------------------------------------
// POST /git/resolve
// ---------------------------------------------------------------------------

pub async fn git_resolve(State(state): State<AppState>, body: Bytes) -> Response {
    let Some(workspace) = active_workspace(&state) else {
        return no_session();
    };
    let body = match parse_body(&body) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let Some(path) = body
        .get("path")
        .and_then(Value::as_str)
        .filter(|path| !trim_js(path).is_empty())
        .map(str::to_owned)
    else {
        return invalid_request("path is required.");
    };
    // `side ?? "mark"`：null / 缺省才回退默认值，其它非字符串一概非法
    let side = match body.get("side") {
        None | Some(Value::Null) => ResolveSide::Mark,
        Some(Value::String(text)) => ResolveSide::parse(text),
        Some(_) => ResolveSide::Invalid,
    };

    let result = run_blocking(move || GitService::new(workspace).resolve(&path, side)).await;
    write_result(result)
}

/// 写操作成功后的统一收尾：发帧 + `{ ok: true }`；失败零帧。
fn write_result(result: Result<(), GitError>) -> Response {
    match result {
        Ok(()) => {
            hooks::notify(HookKind::GitChanged);
            json_response(StatusCode::OK, &serde_json::json!({ "ok": true }))
        }
        Err(error) => send_git_error(&error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_pairs_decode_plus_and_percent_like_url_search_params() {
        let pairs = query_pairs(Some(
            "a=1&b=hello+world&c=%E4%B8%AD&d&e=&f=1&f=2".to_owned(),
        ));
        assert_eq!(query_get(&pairs, "a"), Some("1"));
        assert_eq!(query_get(&pairs, "b"), Some("hello world"));
        assert_eq!(query_get(&pairs, "c"), Some("中"));
        assert_eq!(query_get(&pairs, "d"), Some(""));
        assert_eq!(query_get(&pairs, "e"), Some(""));
        assert_eq!(query_get(&pairs, "f"), Some("1"));
        assert_eq!(query_get(&pairs, "missing"), None);
    }

    #[test]
    fn js_number_matches_the_node_coercions_the_routes_rely_on() {
        assert_eq!(js_number("50"), 50.0);
        assert_eq!(js_number(" 12 "), 12.0);
        assert_eq!(js_number(""), 0.0);
        assert!(js_number("abc").is_nan());
        assert!(js_number("Infinity").is_infinite());
        assert!(js_number("-Infinity").is_infinite() && js_number("-Infinity").is_sign_negative());
        assert_eq!(js_number("0x10"), 16.0);
        assert_eq!(js_number("1e3"), 1000.0);
        assert!(js_number("1_0").is_nan());
    }

    #[test]
    fn status_mapping_follows_git_error_status() {
        assert_eq!(
            status_for(GitErrorCode::InvalidPath),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(status_for(GitErrorCode::NotARepo), StatusCode::CONFLICT);
        assert_eq!(
            status_for(GitErrorCode::GitUnavailable),
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(
            status_for(GitErrorCode::Timeout),
            StatusCode::GATEWAY_TIMEOUT
        );
        assert_eq!(
            status_for(GitErrorCode::GitFailed),
            StatusCode::INTERNAL_SERVER_ERROR
        );
    }
}
