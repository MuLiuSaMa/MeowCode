//! 路由：只读旁路在阶段 1 提供的几条，外加与 Node 同形的 404。
//!
//! 每条路由的参数解析、状态码、响应体都与 `src/server/server.ts` 里对应的分支逐条对齐；
//! 契约测试（`tests/contract.rs`）拿 Node 录制的响应做逐字段比对。

use std::time::Duration;

use axum::body::Body;
use axum::body::Bytes;
use axum::extract::{RawQuery, Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::Response;
use meow_protocol::SessionMessagesResponse;
use meow_protocol::{
    DEFAULT_LIMIT, ErrorBody, HarnessDeleteResponse, HarnessListResponse, HealthResponse,
    MAX_LIMIT, MAX_QUERY_CHARS, MemoryClearResponse, MemoryFileResponse, MemoryListResponse,
    MemoryWriteResponse, RulesResponse, SSE_HEARTBEAT_SECS, SearchResult, ServerResync,
    SessionsResponse,
};
use meow_store::SearchOptions;
use meow_store::js;
use meow_store::memory::{self, MemoryScope};
use std::path::PathBuf;
use tokio::sync::{broadcast, mpsc};
use tokio_stream::{StreamExt, wrappers::ReceiverStream};

use crate::events::frames_after_connect;
use crate::{AppState, json_response};

/// 一个连接上积压这么多帧还没被网络读走，就先不继续塞（背压）。
const SSE_CHANNEL_CAPACITY: usize = 64;

pub async fn health(State(state): State<AppState>) -> Response {
    json_response(
        StatusCode::OK,
        &HealthResponse {
            healthy: true,
            version: state.inner.version.clone(),
        },
    )
}

/// GET /sessions → `{ sessions: SessionSummary[] }`
pub async fn sessions(State(state): State<AppState>) -> Response {
    let catalog = state.inner.catalog.clone();
    // 会话目录的 IO 是同步的：放到阻塞线程池，不占异步工作线程
    let sessions = tokio::task::spawn_blocking(move || catalog.list_sessions()).await;
    match sessions {
        Ok(sessions) => json_response(StatusCode::OK, &SessionsResponse { sessions }),
        Err(error) => json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            &ErrorBody::new("internal", format!("failed to list sessions: {error}")),
        ),
    }
}

/// GET /sessions/search?q=…&limit=…&workspace=…
pub async fn search(State(state): State<AppState>, RawQuery(query): RawQuery) -> Response {
    let query = query.as_deref();
    let raw_query = query_param(query, "q").unwrap_or_default();
    let q = js::trim_js(&raw_query);
    if js::utf16_len(q) > MAX_QUERY_CHARS {
        return json_response(
            StatusCode::BAD_REQUEST,
            &ErrorBody::new(
                "invalid_request",
                format!("q must be at most {MAX_QUERY_CHARS} characters."),
            ),
        );
    }
    if q.is_empty() {
        return json_response(
            StatusCode::OK,
            &SearchResult {
                query: String::new(),
                hits: Vec::new(),
                scanned: 0,
                skipped: 0,
                reindexed: 0,
                truncated: false,
            },
        );
    }

    // `Number(param ?? "")`：缺省是空串，也就是 0，落到默认值
    let raw_limit = js_number(&query_param(query, "limit").unwrap_or_default()).unwrap_or(f64::NAN);
    let limit = if raw_limit.is_finite() && raw_limit > 0.0 {
        raw_limit.floor().min(MAX_LIMIT as f64)
    } else {
        DEFAULT_LIMIT as f64
    };
    let workspace = js::trim_js(&query_param(query, "workspace").unwrap_or_default()).to_owned();
    let options = SearchOptions {
        limit: Some(limit as u32),
        workspace: (!workspace.is_empty()).then_some(workspace),
        exclude_session_id: None,
        hydrate: None,
    };

    let catalog = state.inner.catalog.clone();
    let q = q.to_owned();
    let found = tokio::task::spawn_blocking(move || catalog.search(&q, &options)).await;
    match found {
        Ok(found) => json_response(StatusCode::OK, &found),
        Err(error) => json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            &ErrorBody::new("search_failed", error.to_string()),
        ),
    }
}

/// GET /event：SSE。首帧 `server.connected`，再按 `Last-Event-ID` 补发或整流，之后是实时帧与心跳。
pub async fn event_stream(
    State(state): State<AppState>,
    headers: HeaderMap,
    RawQuery(query): RawQuery,
) -> Response {
    let header_cursor = headers
        .get("last-event-id")
        .and_then(|value| value.to_str().ok())
        .map(ToOwned::to_owned);
    let cursor_source = header_cursor
        .or_else(|| query_param(query.as_deref(), "lastEventId"))
        .unwrap_or_default();
    let requested = requested_cursor(&cursor_source);

    let events = state.inner.events.clone();
    let subscription = events.subscribe();
    let pending = frames_after_connect(&subscription, &state.inner.version, requested);
    let (sender, receiver) = mpsc::channel::<Bytes>(SSE_CHANNEL_CAPACITY);
    tokio::spawn(async move {
        // 握手与补发先走；实时帧由订阅端缓冲，排在他们之后，不会交错重复
        for frame in pending {
            if sender
                .send(Bytes::copy_from_slice(frame.as_bytes()))
                .await
                .is_err()
            {
                return;
            }
        }
        let mut heartbeat = tokio::time::interval(Duration::from_secs(SSE_HEARTBEAT_SECS));
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // interval 的第一拍立即触发：跳过，心跳只按整周期发
        heartbeat.tick().await;
        let mut live = subscription.receiver;
        loop {
            tokio::select! {
                _ = heartbeat.tick() => {
                    // SSE 注释帧：客户端解析器会忽略，但能让两端及时发现半开连接
                    if sender.send(Bytes::from_static(b": ping\n\n")).await.is_err() {
                        break;
                    }
                }
                received = live.recv() => match received {
                    Ok(frame) => {
                        if sender.send(Bytes::copy_from_slice(frame.as_bytes())).await.is_err() {
                            break;
                        }
                    }
                    // 这个连接读得太慢，中间的帧已经丢了：与其悄悄缺一段，不如让它整流
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        let last_seq = events.last_seq();
                        let payload = serde_json::to_string(&ServerResync::new("gap", last_seq))
                            .unwrap_or_else(|_| "{\"type\":\"server.resync\"}".to_owned());
                        let frame = Bytes::from(format!("id: {last_seq}\ndata: {payload}\n\n"));
                        if sender.send(frame).await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                },
            }
            if sender.is_closed() {
                break;
            }
        }
    });

    let stream = ReceiverStream::new(receiver).map(Ok::<_, std::convert::Infallible>);
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-store, no-transform")
        .header(header::CONNECTION, "keep-alive")
        .header("x-accel-buffering", "no")
        .body(Body::from_stream(stream))
        .unwrap_or_else(|error| {
            json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                &ErrorBody::new("internal", error.to_string()),
            )
        })
}

/// GET /session/messages：当前会话的历史与各投影。
///
/// 「当前会话」取自 Node 落盘的 `state.json`。带 `sessionId` 的查询要在 Node 的活跃 runtime
/// 里找，Rust 这边无从判断，所以明确拒绝——路由表写错时应该在这里报出来，而不是悄悄给出
/// 另一段历史。空白值与缺省等价（Node 端 trim 后为空也当作没传）。
pub async fn session_messages(
    State(state): State<AppState>,
    RawQuery(query): RawQuery,
) -> Response {
    let requested = query_param(query.as_deref(), "sessionId").unwrap_or_default();
    if !js::trim_js(&requested).is_empty() {
        return json_response(
            StatusCode::BAD_REQUEST,
            &ErrorBody::new(
                "invalid_request",
                "sessionId lookup is only available on the Node server.",
            ),
        );
    }
    let sessions_dir = state.inner.catalog.sessions_dir().to_path_buf();
    let history =
        tokio::task::spawn_blocking(move || meow_store::history::history(&sessions_dir)).await;
    match history {
        Ok(Some(history)) => crate::json_text(StatusCode::OK, history),
        Ok(None) => json_response(StatusCode::OK, &SessionMessagesResponse::empty()),
        Err(error) => json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            &ErrorBody::new(
                "internal",
                format!("failed to read the session history: {error}"),
            ),
        ),
    }
}

/// 未知路径与方法不匹配：Node 端一律 404，带方法与路径。
pub async fn not_found(request: Request) -> Response {
    let path = request.uri().path().to_owned();
    let method = request.method().to_owned();
    json_response(
        StatusCode::NOT_FOUND,
        &ErrorBody::new("not_found", format!("No route for {method} {path}")),
    )
}

/// 客户端游标：`Number.isInteger(x) && x >= 0` 才算数；读不到游标时 Node 端把它当 0。
fn requested_cursor(raw: &str) -> Option<u64> {
    let number = js_number(raw)?;
    (number.is_finite() && number.fract() == 0.0 && number >= 0.0).then_some(number as u64)
}

/// JS 的 `Number(x)`：`None` 表示 NaN。空串是 0（读不到 `Last-Event-ID` 时就走这条）。
/// 十六进制等冷门字面量不处理，当成 NaN。
fn js_number(raw: &str) -> Option<f64> {
    let text = js::trim_js(raw);
    if text.is_empty() {
        return Some(0.0);
    }
    match text {
        "Infinity" | "+Infinity" => return Some(f64::INFINITY),
        "-Infinity" => return Some(f64::NEG_INFINITY),
        _ => {}
    }
    let body = text.strip_prefix(['+', '-']).unwrap_or(text);
    if body.is_empty()
        || !body
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'.' | b'e' | b'E' | b'+' | b'-'))
    {
        return None;
    }
    // 只校验数字部分；解析要带上符号，否则 "-1" 会变成 1 混过非负检查
    text.parse::<f64>().ok()
}

/// `URLSearchParams.get(name)` 的等价物：`+` 视为空格，百分号解码按 UTF-8（非法序列变 U+FFFD），
/// 非法转义原样保留。同名多个取第一个。
fn query_param(query: Option<&str>, name: &str) -> Option<String> {
    let query = query?;
    query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .find_map(|pair| {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            (percent_decode(&key.replace('+', " ")) == name)
                .then(|| percent_decode(&value.replace('+', " ")))
        })
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            if let Ok(byte) = u8::from_str_radix(&input[index + 1..index + 3], 16) {
                out.push(byte);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

// ---------------------------------------------------------------------------
// 跨会话记忆（/memory、/memory/file）
// ---------------------------------------------------------------------------
//
// 这五条只依赖磁盘与环境变量：`cwd` 来自 query/body 或配置里的 workspace，
// user 层落在 home_dir 下，都不碰 Node 的活跃会话 runtime，所以旁路能独立提供。

const INVALID_SCOPE_MESSAGE: &str = "scope must be \"user\" or \"project\".";
const INVALID_NAME_MESSAGE: &str =
    "Memory names are lowercase kebab-case (letters, digits, hyphens).";

fn invalid_scope() -> Response {
    json_response(
        StatusCode::BAD_REQUEST,
        &ErrorBody::new("invalid_scope", INVALID_SCOPE_MESSAGE),
    )
}

fn invalid_name() -> Response {
    json_response(
        StatusCode::BAD_REQUEST,
        &ErrorBody::new("invalid_name", INVALID_NAME_MESSAGE),
    )
}

fn memory_not_found(name: &str, scope: MemoryScope) -> Response {
    json_response(
        StatusCode::NOT_FOUND,
        &ErrorBody::new(
            "not_found",
            format!("Memory \"{name}\" not found in {} scope.", scope.as_str()),
        ),
    )
}

/// Node 路由链最外层的 catch-all：处理分支里抛出的任何错误都回 400 `invalid_request` + 错误文本。
fn invalid_request(message: impl std::fmt::Display) -> Response {
    json_response(
        StatusCode::BAD_REQUEST,
        &ErrorBody::new("invalid_request", message.to_string()),
    )
}

/// `query.get("cwd")?.trim() || pluginsWorkspace`：trim 后为空就回落到配置里的 workspace。
fn resolve_cwd(state: &AppState, raw: Option<&str>) -> PathBuf {
    raw.map(js::trim_js)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| state.inner.workspace.clone())
}

/// `query.get("name")?.trim() ?? ""`：缺参数是空串，随后被名字校验挡掉。
fn trimmed_param(query: Option<&str>, name: &str) -> String {
    query_param(query, name)
        .map(|value| js::trim_js(&value).to_owned())
        .unwrap_or_default()
}

/// `String(body.content ?? "")`：字符串原样，null/缺省是空串，其余按 JS 的 String() 规则。
/// 数字只对齐整数与常规小数——指数与 `-0` 的 JS 写法没有逐位复刻，渲染层实际只传字符串。
fn js_string_of(value: Option<&serde_json::Value>) -> String {
    match value {
        None | Some(serde_json::Value::Null) => String::new(),
        Some(serde_json::Value::String(text)) => text.clone(),
        Some(serde_json::Value::Bool(flag)) => flag.to_string(),
        Some(serde_json::Value::Number(number)) => match number.as_i64() {
            Some(int) => int.to_string(),
            None => number.to_string(),
        },
        Some(serde_json::Value::Array(items)) => items
            .iter()
            .map(|item| js_string_of(Some(item)))
            .collect::<Vec<_>>()
            .join(","),
        Some(serde_json::Value::Object(_)) => "[object Object]".to_owned(),
    }
}

/// GET /memory → `{ user, project }`
pub async fn memory_list(State(state): State<AppState>, RawQuery(query): RawQuery) -> Response {
    let cwd = resolve_cwd(&state, query_param(query.as_deref(), "cwd").as_deref());
    let home_dir = state.inner.home_dir.clone();
    let body = tokio::task::spawn_blocking(move || MemoryListResponse {
        user: memory::list_memory_items(&memory::memory_dir_for(
            MemoryScope::User,
            &cwd,
            &home_dir,
        )),
        project: memory::list_memory_items(&memory::memory_dir_for(
            MemoryScope::Project,
            &cwd,
            &home_dir,
        )),
    })
    .await;
    match body {
        Ok(body) => json_response(StatusCode::OK, &body),
        Err(error) => invalid_request(error),
    }
}

/// DELETE /memory?scope=… → `{ scope, cleared }`
pub async fn memory_clear(State(state): State<AppState>, RawQuery(query): RawQuery) -> Response {
    let query = query.as_deref();
    let Some(scope) = MemoryScope::parse(query_param(query, "scope").as_deref()) else {
        return invalid_scope();
    };
    let dir = memory_dir(
        &state,
        scope,
        &resolve_cwd(&state, query_param(query, "cwd").as_deref()),
    );
    match tokio::task::spawn_blocking(move || memory::clear_memories(&dir)).await {
        Ok(Ok(cleared)) => json_response(
            StatusCode::OK,
            &MemoryClearResponse {
                scope: scope.as_str().to_owned(),
                cleared: cleared as u32,
            },
        ),
        Ok(Err(error)) => invalid_request(error),
        Err(error) => invalid_request(error),
    }
}

/// GET /memory/file?scope=…&name=… → `{ name, scope, content, created }`
pub async fn memory_file_read(
    State(state): State<AppState>,
    RawQuery(query): RawQuery,
) -> Response {
    let query = query.as_deref();
    let Some(scope) = MemoryScope::parse(query_param(query, "scope").as_deref()) else {
        return invalid_scope();
    };
    let name = trimmed_param(query, "name");
    if !memory::is_valid_memory_name(&name) {
        return invalid_name();
    }
    let dir = memory_dir(
        &state,
        scope,
        &resolve_cwd(&state, query_param(query, "cwd").as_deref()),
    );
    let for_task = name.clone();
    match tokio::task::spawn_blocking(move || memory::read_memory(&dir, &for_task)).await {
        Ok(Some(record)) => json_response(
            StatusCode::OK,
            &MemoryFileResponse {
                name: record.name,
                scope: scope.as_str().to_owned(),
                content: record.raw,
                created: record.created,
            },
        ),
        Ok(None) => memory_not_found(&name, scope),
        Err(error) => invalid_request(error),
    }
}

/// PUT /memory/file ← `{ scope, name, content, cwd? }` → `{ success: true }`
pub async fn memory_file_write(State(state): State<AppState>, body: Bytes) -> Response {
    let Ok(json) = serde_json::from_slice::<serde_json::Value>(&body) else {
        return invalid_request("invalid JSON body");
    };
    let Some(scope) = MemoryScope::parse(json.get("scope").and_then(|value| value.as_str())) else {
        return invalid_scope();
    };
    let name = json
        .get("name")
        .and_then(|value| value.as_str())
        .map(js::trim_js)
        .unwrap_or_default()
        .to_owned();
    if !memory::is_valid_memory_name(&name) {
        return invalid_name();
    }
    let cwd = json
        .get("cwd")
        .and_then(|value| value.as_str())
        .map(js::trim_js)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| state.inner.workspace.clone());
    let content = js_string_of(json.get("content"));
    let dir = memory_dir(&state, scope, &cwd);
    match tokio::task::spawn_blocking(move || memory::write_memory_file(&dir, &name, &content))
        .await
    {
        Ok(Ok(())) => json_response(StatusCode::OK, &MemoryWriteResponse { success: true }),
        Ok(Err(error)) => invalid_request(error),
        Err(error) => invalid_request(error),
    }
}

/// DELETE /memory/file?scope=…&name=… → `{ success: true }`；文件与索引都不存在时 404。
pub async fn memory_file_delete(
    State(state): State<AppState>,
    RawQuery(query): RawQuery,
) -> Response {
    let query = query.as_deref();
    let Some(scope) = MemoryScope::parse(query_param(query, "scope").as_deref()) else {
        return invalid_scope();
    };
    let name = trimmed_param(query, "name");
    if !memory::is_valid_memory_name(&name) {
        return invalid_name();
    }
    let dir = memory_dir(
        &state,
        scope,
        &resolve_cwd(&state, query_param(query, "cwd").as_deref()),
    );
    let for_task = name.clone();
    match tokio::task::spawn_blocking(move || memory::delete_memory(&dir, &for_task)).await {
        Ok(Ok(true)) => json_response(StatusCode::OK, &MemoryWriteResponse { success: true }),
        Ok(Ok(false)) => memory_not_found(&name, scope),
        Ok(Err(error)) => invalid_request(error),
        Err(error) => invalid_request(error),
    }
}

fn memory_dir(state: &AppState, scope: MemoryScope, cwd: &std::path::Path) -> PathBuf {
    memory::memory_dir_for(scope, cwd, &state.inner.home_dir)
}

// ---------------------------------------------------------------------------
// 项目规则（GET /rules、GET /rules/file）
// ---------------------------------------------------------------------------
//
// 写路径（PUT / DELETE /rules/file）会调 `invalidateInstructions()` 失效 Node runtime 的指令
// 缓存，跨进程做不了，所以仍然留在 Node；这里只接管两条只读。

const INVALID_RULE_NAME_MESSAGE: &str =
    "Rule names are lowercase kebab-case (letters, digits, hyphens).";

/// `query.cwd?.trim() || runtime.current?.cwd || pluginsWorkspace`。
///
/// 与记忆不同，规则多一层「当前会话」：渲染层的 `listRules(workspace?)` 是可选参数，
/// 不传就落到 Node 的活跃会话上。Rust 侧用 `state.json` 推同一个值。
fn resolve_rules_cwd(state: &AppState, raw: Option<&str>) -> PathBuf {
    if let Some(value) = raw.map(js::trim_js).filter(|value| !value.is_empty()) {
        return PathBuf::from(value);
    }
    match meow_store::active_cwd(state.inner.catalog.sessions_dir(), &state.inner.workspace) {
        Some(cwd) => PathBuf::from(cwd),
        None => state.inner.workspace.clone(),
    }
}

/// GET /rules → `{ rules: RuleSummary[] }`
pub async fn rules_list(State(state): State<AppState>, RawQuery(query): RawQuery) -> Response {
    let cwd = resolve_rules_cwd(&state, query_param(query.as_deref(), "cwd").as_deref());
    match tokio::task::spawn_blocking(move || meow_store::rules::list_rules(&cwd)).await {
        Ok(rules) => json_response(StatusCode::OK, &RulesResponse { rules }),
        Err(error) => invalid_request(error),
    }
}

/// GET /rules/file?cwd=…&name=… → `{ name, content, mtime }`
pub async fn rules_file_read(State(state): State<AppState>, RawQuery(query): RawQuery) -> Response {
    let query = query.as_deref();
    let name = trimmed_param(query, "name");
    if !meow_store::rules::is_valid_rule_name(&name) {
        return json_response(
            StatusCode::BAD_REQUEST,
            &ErrorBody::new("invalid_name", INVALID_RULE_NAME_MESSAGE),
        );
    }
    let cwd = resolve_rules_cwd(&state, query_param(query, "cwd").as_deref());
    let for_task = name.clone();
    match tokio::task::spawn_blocking(move || meow_store::rules::read_rule(&cwd, &for_task)).await {
        Ok(Ok(Some(record))) => json_response(StatusCode::OK, &record),
        Ok(Ok(None)) => json_response(
            StatusCode::NOT_FOUND,
            &ErrorBody::new("not_found", format!("Rule \"{name}\" not found.")),
        ),
        // 工作区边界拒绝（.meowcode/rules 是指向外部的 junction）：Node 端 readRule 抛出，
        // 由路由链最外层的 catch-all 回 400
        Ok(Err(message)) => invalid_request(message),
        Err(error) => invalid_request(error),
    }
}

// ---------------------------------------------------------------------------
// 主 Agent 架构图（GET /harness/list、DELETE /harness/architecture）
// ---------------------------------------------------------------------------
//
// 只接管这两条：`create` / `rename` 要 `validateHarnessDocument` 与三档内置种子图，
// `GET`/`PUT /harness` 还要 `runtime.refreshHarness(true)`，都留在 Node。

/// `query.workspace?.trim() || runtime.current?.cwd`——**没有**第三层兜底，取不到就报错。
fn resolve_harness_workspace(state: &AppState, raw: Option<&str>) -> Option<PathBuf> {
    if let Some(value) = raw.map(js::trim_js).filter(|value| !value.is_empty()) {
        return Some(PathBuf::from(value));
    }
    meow_store::current_cwd(state.inner.catalog.sessions_dir()).map(PathBuf::from)
}

/// GET /harness/list → `{ workspace, architectures }`
pub async fn harness_list(State(state): State<AppState>, RawQuery(query): RawQuery) -> Response {
    let Some(workspace) = resolve_harness_workspace(
        &state,
        query_param(query.as_deref(), "workspace").as_deref(),
    ) else {
        return json_response(
            StatusCode::NOT_FOUND,
            &ErrorBody::new("no_session", "No active session; pass ?workspace=."),
        );
    };
    let response_workspace = workspace.to_string_lossy().into_owned();
    match tokio::task::spawn_blocking(move || meow_store::harness::list_architectures(&workspace))
        .await
    {
        Ok(architectures) => json_response(
            StatusCode::OK,
            &HarnessListResponse {
                workspace: response_workspace,
                architectures,
            },
        ),
        Err(error) => invalid_request(error),
    }
}

/// 异步路由用的转发出口：blocking HTTP 放阻塞池，宿主卡住时不占 tokio worker。
pub(crate) async fn peer_passthrough_async(
    method: &'static str,
    path: impl Into<String>,
    body: Option<Vec<u8>>,
) -> Option<Response> {
    let path = path.into();
    tokio::task::spawn_blocking(move || peer_passthrough(method, &path, body.as_deref()))
        .await
        .ok()
        .flatten()
}

/// 插件运行态路由的转发出口：薄 Node 插件宿主在线时原样返回它的状态码与正文。
///
/// `None` = 没有宿主（契约测试 / Node 还没就绪 / Node 已退出），调用方走本地静态兜底。
pub(crate) fn peer_passthrough(method: &str, path: &str, body: Option<&[u8]>) -> Option<Response> {
    let reply = if method == "GET" {
        crate::node_peer::proxy_get(path)
    } else {
        crate::node_peer::proxy_post(path, body.unwrap_or_default())
    }?;
    let status = StatusCode::from_u16(reply.status).unwrap_or(StatusCode::BAD_GATEWAY);
    let content_type = reply
        .content_type
        .unwrap_or_else(|| "application/json; charset=utf-8".to_owned());
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::from(reply.body))
        .ok()
}

/// DELETE /harness/architecture?workspace=…&id=… → `{ workspace, id, deleted: true }`
pub async fn harness_architecture_delete(
    State(state): State<AppState>,
    RawQuery(query): RawQuery,
) -> Response {
    let query = query.as_deref();
    let Some(workspace) =
        resolve_harness_workspace(&state, query_param(query, "workspace").as_deref())
    else {
        return json_response(
            StatusCode::BAD_REQUEST,
            &ErrorBody::new(
                "invalid_request",
                "workspace or an active session is required.",
            ),
        );
    };
    // `url.searchParams.get("id") ?? ""`：不 trim，原样参与校验与报错文案
    let id = query_param(query, "id").unwrap_or_default();
    if !meow_store::harness::is_architecture_id(&id) || meow_store::harness::is_builtin_id(&id) {
        return json_response(
            StatusCode::BAD_REQUEST,
            &ErrorBody::new(
                "invalid_request",
                format!("cannot delete architecture {id}"),
            ),
        );
    }
    let response_workspace = workspace.to_string_lossy().into_owned();
    let for_task = id.clone();
    match tokio::task::spawn_blocking(move || {
        meow_store::harness::delete_architecture(&workspace, &for_task)
    })
    .await
    {
        Ok(true) => json_response(
            StatusCode::OK,
            &HarnessDeleteResponse {
                workspace: response_workspace,
                id,
                deleted: true,
            },
        ),
        Ok(false) => json_response(
            StatusCode::NOT_FOUND,
            &ErrorBody::new("not_found", format!("architecture {id} not found.")),
        ),
        Err(error) => invalid_request(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_params_follow_url_search_params() {
        let query = "q=%E5%A2%9E%E9%87%8F+parser&limit=abc&workspace=D%3A%2Fwork&flag&q=second";
        assert_eq!(
            query_param(Some(query), "q").as_deref(),
            Some("增量 parser")
        );
        assert_eq!(query_param(Some(query), "limit").as_deref(), Some("abc"));
        assert_eq!(
            query_param(Some(query), "workspace").as_deref(),
            Some("D:/work")
        );
        // 没有等号的键值是空串
        assert_eq!(query_param(Some(query), "flag").as_deref(), Some(""));
        assert_eq!(query_param(Some(query), "missing"), None);
        assert_eq!(query_param(None, "q"), None);
        // 非法转义原样保留；键名本身也可以被转义
        assert_eq!(
            query_param(Some("q=100%25&%71=x"), "q").as_deref(),
            Some("100%")
        );
    }

    #[test]
    fn cursor_parsing_matches_number_then_is_integer() {
        assert_eq!(requested_cursor(""), Some(0));
        assert_eq!(requested_cursor(" 42 "), Some(42));
        assert_eq!(requested_cursor("1e3"), Some(1000));
        assert_eq!(requested_cursor("12.5"), None);
        assert_eq!(requested_cursor("-1"), None);
        assert_eq!(requested_cursor("abc"), None);
    }
}
