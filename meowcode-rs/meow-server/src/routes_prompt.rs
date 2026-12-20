//! `POST /session/prompt`：真正从 HTTP 起一个回合。
//!
//! 对齐 `src/server/server.ts:3082` 的分支（Node 的 `AgentRuntime.prompt` 在
//! `src/agent/runtime.ts:3530`）：
//!
//! ```text
//! 解析 body → 附件 → 消息非空 → sessionId → 解析会话（404 / 409）→ queueId
//!          → 视觉 / PDF 模态 → 长度上限 → 202 { accepted: true } → 回合在后台跑
//! ```
//!
//! 响应是 **202 立刻返回**，不是流式：回合的 `message_start` / `assistant_delta` /
//! `turn_complete` … 全部经 [`EventHub`] 走 `/event` 的 SSE（与 Node 的 `broadcast` 同一套
//! 重放 / 整流语义）。契约见 `fixtures/prompt-route/cases.json`（`scripts/rust-prompt-route-contract.mjs`）。
//!
//! # 会话 actor（同会话串行、跨会话并行）
//!
//! `SessionStore` 是 `!Send` 的（`StoreEnv` 里的 `Box<dyn IdSource>`），所以回合不能跨线程
//! 搬运，也不能放进 `Arc<Mutex<…>>`。这里给每条会话一个**专用线程**（一条会话一个
//! `tokio` 单线程 runtime），`HostSession` 只活在那个线程里：
//!
//! - 同一会话的 prompt 进同一条无界通道，按到达顺序串行执行 —— 与 Node 的
//!   `promptQueue` 一样是**排队**，不是拒绝（HTTP 一律 202 `{ accepted: true }`）；
//! - 不同会话各自一条线程，互不影响（Node 的 `backgroundRuntimes` 也是并行的）。
//!
//! # 排队项（`queued_prompt`）
//!
//! 会话忙（有回合在跑或在通道里等着）时，新 prompt 走 Node `prompt()` 的入队分支
//! （`runtime.ts:3549-3566`）：登记成 [`SessionQueue`] 里的排队项（可经 `queue/remove|reorder|edit`
//! 移除 / 排序 / 编辑），轮到它时 `turn_start` 落 `queueId`。body 自带 `queueId` 而会话不忙时，
//! 是重发一条恢复的排队项：直接起回合并带上那个 id，磁盘上的旧条目随之被判成已交付。
//!
//! **落盘时机与 Node 不同**。会话文件只有一个写者——本会话的线程，而它在回合运行期间被
//! `run_turn` 独占；HTTP 线程只能把排队条目放进代写槽（[`SessionWriteSpool`]），由会话线程在
//! 自己的下一个写入点（写会话文件 / 写 partial 之前，以及每个回合开始前）取出来落盘：
//!
//! - 模型流式输出期间，partial 检查点按 1s / 2KB 节流，条目最多等一个节流周期；
//! - 模型完全静默、或长命令执行期间没有写入点，条目要等到那之后——这个窗口内进程被杀，
//!   该条目不会留在磁盘上（Node 是在 HTTP 请求返回前就落盘）。
//!
//! 进程重启后内存队列是空的；磁盘上没交付的条目由 `recoveredQueue` 读出来，等用户重发
//! （Node 同样不自动续跑）。契约见 `tests/prompt_queue.rs` 与 `meow-session/tests/write_spool.rs`。
//! 契约用例 `prompt.busy` 只比对两次 202 的响应体（`fixtures/prompt-route/cases.json` 里
//! `expect.turn` 不出现）。
//!
//! 打开会话之后、跑第一个 job 之前先做一次恢复（Node 的 `switchSession` → `recoverSession`，
//! `src/agent/runtime.ts:2628`）：上次进程被杀留下的半截回合（只有 `turn_start`、缺 tool 结果、
//! `.partial/` 残文、未决审批、未闭合压缩）先收尾，再组装历史、跑新回合。契约见
//! `fixtures/session-resume/`（`scripts/rust-session-resume-contract.mjs`）。
//!
//! # 刻意没接 / 缺少的能力
//!
//! 1. **交互审批**：`TurnHost::approve` 是同步的（见 `turn_host.rs` 模块文档缺口 1），
//!    `ask` 模式下 [`ServerTurnHost`] 默认 [`DenyAll`](crate::turn_host::DenyAll)。本路由没有
//!    「注入自动放行」的入口，所以 `ask` 的写类工具会全部被拒。
//! 2. **`promptTooLarge`**：Node 在入口按 provider 的 `contextWindow` + token 估算拒绝放不进
//!    窗口的单条消息（`runtime.ts:10149`）。估算器在 `src/agent/context.ts`，Rust 侧还没迁，
//!    这里只卡 `MAX_PROMPT_TEXT_CHARS`。
//! 3. **斜杠命令展开**（`commandIndex.resolve`）、**插件 `prompt_submit` hook**、**system prompt /
//!    指令装配**：都依赖插件系统与 `meow-context` 的指令层，本批次没有装配入口。
//! 4. **`task` / `run_command` / MCP 工具**：发给模型的工具目录只保留 `HostToolRunner` 真正能
//!    执行的 11 个工具（见 [`EXECUTABLE_TOOLS`]），其余定义即便发出去也只会回
//!    `Unknown tool`。
//! 5. **provider / 审批模式的运行时热更新**：provider 从环境变量 `MEOWCODE_PROVIDERS` +
//!    `MEOWCODE_PROVIDER_ID` 读（与 Node 启动时同一条来源，桌面端 `buildServerEnv` 注入）。
//!    Node 的 `PUT /config/providers` 只改 Node 内存，Rust 进程看不到；审批模式则从会话文件里
//!    最后一条 `session_settings` 读（Node 每次切换都落盘），所以切换模式在 Rust 侧也能生效。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex, OnceLock};

use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;

use meow_core::governance::{Governance, GovernanceMode};
use meow_core::task::TaskState;
use meow_core::tools::ToolCallInput;
use meow_core::turn::{TurnHost, TurnPlan};
use meow_protocol::ErrorBody;
use meow_session::SessionError;
use meow_session::SessionStore;
use meow_session::json::{JsString, JsValue};
use meow_session::{Clock, IdSource, RandomIds, SessionWriteSpool, SpooledWrite};
use serde_json::{Map, Value};

use crate::approvals::{ApprovalBroker, InteractiveApproval};
use crate::events::EventHub;
use crate::provider_registry::{accepts_images, accepts_pdf};
use crate::runtime_settings::RuntimeSettings;
use crate::turn_host::{AbortFlag, HostSession, ServerTurnHost};
use crate::{AppState, json_response};

/// Node 的单条 prompt 上限（`server.ts:616`）。JS 的 `.length` 是 UTF-16 码元。
const MAX_PROMPT_TEXT_CHARS: usize = 1_000_000;
/// 单条消息最多 3 张图（`server.ts:601`）。
const MAX_PROMPT_IMAGES: usize = 3;
/// 单张图 base64 上限（`server.ts:602`）。
const MAX_PROMPT_IMAGE_BASE64: usize = 2_600_000;
/// 单条消息最多 2 份 PDF（`server.ts:610`）。
const MAX_PROMPT_DOCUMENTS: usize = 2;
/// 单份 PDF base64 上限（`server.ts:611`）。
const MAX_PROMPT_DOCUMENT_BASE64: usize = 28_000_000;
/// `queueId` 上限（`server.ts:3121`）。
const MAX_QUEUE_ID_CHARS: usize = 100;

/// `HostToolRunner` 真正实现了的工具（`READ_TOOLS` + `meow-tool-write` 的 6 个写类工具 +
/// `run_command` / `job` / `meow-tool-misc` 的 5 个）。
///
/// 工具目录从 `fixtures/tools/tool-definitions.json` 读——那份 fixture 是 Node
/// `toolDefinitions` 的逐字节导出（`meow-tools` 的契约测试守着它）。名单里的名字都必须有
/// 执行器，否则发出去只会回 `Unknown tool`。`task` 不在这里：它要按会话档位重写角色与并发
/// 上限，由 [`crate::task_runtime::tool_catalog_with_task`] 追加。
/// 静态定义里只剩 `task` 不在这份名单。
/// 插件创作三件套的定义（内置插件动态注册，静态表里没有）。
///
/// Node 把它们挂在 `runtime.ts:2193-2196` 的 `[...combined, ...pluginTools]`，也就是
/// `admit` 与 MCP 之后；顺序影响工具前缀缓存，调用方要照这个位置追加。
pub fn plugin_tool_definitions() -> Vec<Value> {
    // 薄 Node 宿主在线时以它的动态工具表为准（含三件套与已安装插件注册的工具），
    // 空表也照用（宿主没注册就不对外宣告）；离线时才回落到 Rust 内置的创作三件套。
    if let Some(definitions) = crate::node_peer::dynamic_tool_definitions() {
        return definitions;
    }
    crate::tool_authoring::definitions()
}

/// [`plugin_tool_definitions`] 的异步版本：给 async 路由用，避免 blocking HTTP 占住
/// tokio worker（宿主卡住时会拖住 `/event` 之类的高频请求）。
pub async fn plugin_tool_definitions_async() -> Vec<Value> {
    tokio::task::spawn_blocking(plugin_tool_definitions)
        .await
        .unwrap_or_else(|_| crate::tool_authoring::definitions())
}

const EXECUTABLE_TOOLS: [&str; 31] = [
    "list_dir",
    "read_file",
    "read_many",
    "glob",
    "grep",
    "write_file",
    "edit_file",
    "multi_edit",
    "delete_file",
    "move_file",
    "apply_patch",
    "run_command",
    "job",
    "git",
    "memory_read",
    "memory_write",
    "memory_delete",
    "update_plan",
    // 虚拟工具与 misc 执行器：这三个都有真实落点（回合分支 / `tool_misc`），
    // 之前漏在名单外，模型看不到就用不了。
    "ask_user",
    "context_status",
    "session_search",
    "read_video",
    "show_video",
    "web_search",
    "web_fetch",
    // LSP 诊断与动态工具检索（`tool_misc`），以及插件创作三件套（`tool_authoring`）
    "diagnostics",
    "tool_search",
    "run_code",
    "plugin_authoring_guide",
    "create_skill",
    "create_plugin",
];

// ---------------------------------------------------------------------------
// POST /session/prompt
// ---------------------------------------------------------------------------

/// `POST /session/prompt` → `202 { accepted: true }`（回合在会话线程里跑）。
pub async fn session_prompt(State(state): State<AppState>, body: Bytes) -> Response {
    let body = match parse_json_body(&body) {
        Ok(body) => body,
        Err(message) => return invalid_request(&message),
    };
    let attachments = match parse_attachments(&body) {
        Ok(attachments) => attachments,
        Err(message) => return invalid_request(&message),
    };
    // 只发附件不写字是合法的（截图 / 拖 PDF 后直接回车）；两者都没有才拒绝。
    let message = body.get("message").and_then(Value::as_str).unwrap_or("");
    if meow_store::js::is_blank_js(message) && attachments.is_empty() {
        return invalid_request("message must be a non-empty string");
    }
    let session_id = match optional_session_id(&body) {
        Ok(session_id) => session_id,
        Err(()) => return invalid_request("sessionId must be a non-empty string"),
    };
    let session_path = match resolve_session(&state, session_id.as_deref()).await {
        Ok(path) => path,
        Err(response) => return response,
    };
    if let Some(queue_id) = body.get("queueId") {
        let valid = queue_id
            .as_str()
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .is_some_and(|id| utf16_len(id) <= MAX_QUEUE_ID_CHARS);
        if !valid {
            return invalid_request("queueId must be a non-empty string");
        }
    }
    if crate::routes_session_compact::is_compacting() {
        return json_response(
            StatusCode::CONFLICT,
            &ErrorBody::new("compaction_running", "正在压缩对话历史，完成后再发送。"),
        );
    }
    // 本会话记住的模型优先（Node 的 target 是带 providerId 的 runtime），没有才回落激活项。
    let provider = SessionStore::load(&session_path)
        .ok()
        .and_then(|store| turn_provider(&store))
        .or_else(active_provider);
    if !attachments.images.is_empty() && !accepts_images(provider.as_ref()) {
        return json_response(
            StatusCode::BAD_REQUEST,
            &ErrorBody::new(
                "vision_disabled",
                "当前模型未开启识图。请在设置 → 模型里勾选「图片」输入模态后再发送图片。",
            ),
        );
    }
    if !attachments.documents.is_empty() && !accepts_pdf(provider.as_ref()) {
        return json_response(
            StatusCode::BAD_REQUEST,
            &ErrorBody::new(
                "pdf_disabled",
                "当前模型未开启 PDF 输入。请在设置 → 模型里勾选「PDF」输入模态（需要 Anthropic Messages 或 OpenAI Responses 协议）。",
            ),
        );
    }
    let prompt_text = message.to_owned();
    // 斜杠命令（markdown 声明式 / 插件代码式）：命中则展开，未命中原样透传。插件命令 chip 的
    // 首行标记保留给前端渲染卡片，命令本体在空行之后（`server.ts:3150-3168`）。
    // 展开失败按原文发送——插件的问题不该打断用户输入。
    let prompt_text = {
        // 命令根在工作区与 home 下：cwd 取会话头（与回合同源），读不到就跳过展开。
        let workspace = SessionStore::load(&session_path)
            .ok()
            .and_then(|store| session_cwd(&store))
            .map(std::path::PathBuf::from);
        let home = crate::tool_misc::default_home_dir();
        // 插件代码命令会走本机回环 HTTP：放进阻塞池，宿主卡住时不占 tokio worker
        let expansion = match workspace {
            Some(workspace) => {
                let text = prompt_text.clone();
                tokio::task::spawn_blocking(move || {
                    crate::slash_commands::expand_prompt_checked(
                        &text,
                        &workspace,
                        &home,
                        // 插件代码命令转发到薄 Node 宿主；宿主离线时等同 NoPluginCommands
                        &crate::slash_commands::PeerPluginCommands,
                    )
                })
                .await
                .unwrap_or_else(|error| Err(error.to_string()))
            }
            None => Ok(None),
        };
        match expansion {
            Ok(Some(expanded)) => expanded,
            Ok(None) => prompt_text,
            Err(error) => {
                eprintln!("[meow-server] command expansion failed: {error}");
                prompt_text
            }
        }
    };
    let length = utf16_len(&prompt_text);
    if length > MAX_PROMPT_TEXT_CHARS {
        return json_response(
            StatusCode::PAYLOAD_TOO_LARGE,
            &ErrorBody::new(
                "prompt_too_large",
                format!(
                    "消息过长（{} 字符，最多 {}）。请把大段内容放进文件后让模型读取。",
                    group_digits(&length.to_string()),
                    group_digits(&MAX_PROMPT_TEXT_CHARS.to_string()),
                ),
            ),
        );
    }
    // `runtime.promptTooLarge`：历史可以交给压缩，当前这一条不能——入口就用真实 token 估算
    // 拒绝，别先发给模型再吃 400。窗口 / 输出预留都来自当前服务商。
    if let Some(error) = prompt_too_large(provider.as_ref(), &prompt_text, &attachments) {
        return json_response(
            StatusCode::PAYLOAD_TOO_LARGE,
            &ErrorBody::new("prompt_too_large", error.message()),
        );
    }
    // 悬浮岛模型：从悬浮岛发送时先把目标会话切到配置的模型（Node `server.ts:3101`）。
    // 配置项缺失 / 未知 / 已停用时保持会话当前模型。
    if body.get("island").and_then(Value::as_bool) == Some(true) {
        apply_island_provider(&session_path);
    }
    // body 自带的 `queueId`：重发一条恢复的排队项时带上，`turn_start` 落它而不是 `text`
    let queue_id = body
        .get("queueId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_owned);
    let interrupt = body.get("interrupt").and_then(Value::as_bool) == Some(true);
    enqueue(
        state.inner.events.clone(),
        state.approvals(),
        session_path.clone(),
        queue_id,
        prompt_text,
        attachments.images,
        attachments.documents,
        interrupt,
    );
    json_response(
        StatusCode::ACCEPTED,
        &serde_json::json!({ "accepted": true }),
    )
}

fn invalid_request(message: &str) -> Response {
    json_response(
        StatusCode::BAD_REQUEST,
        &ErrorBody::new("invalid_request", message),
    )
}

/// Node 的 `readJsonBody`：空 body 当 `{}`，解析失败抛错 → 外层 catch 回 400 invalid_request。
fn parse_json_body(body: &Bytes) -> Result<Value, String> {
    if body.is_empty() {
        return Ok(Value::Object(Map::new()));
    }
    serde_json::from_slice(body).map_err(|error| format!("Invalid JSON body: {error}"))
}

/// `invalidSessionId(value)`：`undefined` 放行；其余必须是 trim 后非空的字符串。
fn optional_session_id(body: &Value) -> Result<Option<String>, ()> {
    match body.get("sessionId") {
        None => Ok(None),
        Some(Value::String(value)) => {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                Err(())
            } else {
                Ok(Some(trimmed.to_owned()))
            }
        }
        Some(_) => Err(()),
    }
}

/// 解析 `body.sessionId` 指向的会话文件；不带 sessionId 时用 `state.json` 的当前会话。
///
/// Node 的 `resolveRuntime` 只认两种会话：**当前会话**与**后台 runtime**（`backgroundRuntimes`）。
/// Rust 没有常驻 runtime，等价物是「`state.json` 指向的会话」与「已经投过回合、actor 线程
/// 还在的会话」——其余一律 404 `session_not_found`（Node 的文案就是「不在跑」）。会话文件
/// 存在但既不是当前会话、也没起过回合时同样 404，与 Node 一致。
///
/// `state.json` 缺失 / 指向的文件没了时与 Node 启动恢复失败一样回 409 no_session
/// （与 `/session/messages` 等只读路由同一条来源，见 `routes_session_read.rs` 的模块文档）。
pub(crate) async fn resolve_session(
    state: &AppState,
    session_id: Option<&str>,
) -> Result<PathBuf, Response> {
    let sessions_dir = state.inner.catalog.sessions_dir().to_path_buf();
    let current = tokio::task::spawn_blocking(move || {
        meow_store::history::current_session_file(&sessions_dir)
    })
    .await
    .ok()
    .flatten()
    .filter(|path| path.is_file());
    let Some(session_id) = session_id else {
        return current.ok_or_else(no_session);
    };
    let id = session_id.to_owned();
    let catalog = state.inner.clone();
    let path = tokio::task::spawn_blocking(move || {
        catalog
            .catalog
            .list_sessions()
            .into_iter()
            .find(|session| session.id == id)
            .map(|session| PathBuf::from(session.file_path))
    })
    .await
    .ok()
    .flatten()
    .ok_or_else(not_running)?;
    let is_current = current.as_deref() == Some(path.as_path());
    let is_running = actors()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .contains_key(&path);
    if is_current || is_running {
        Ok(path)
    } else {
        Err(not_running())
    }
}

fn no_session() -> Response {
    json_response(
        StatusCode::CONFLICT,
        &ErrorBody::new("no_session", "No active session. Create a session first."),
    )
}

fn not_running() -> Response {
    json_response(
        StatusCode::NOT_FOUND,
        &ErrorBody::new("session_not_found", "That session is not running."),
    )
}

// ---------------------------------------------------------------------------
// 附件校验（与 `parsePromptAttachments` 逐条一致）
// ---------------------------------------------------------------------------

/// 归一化后的附件（与 Node 的 `ToolImage` / `ToolDocument` 同形同键序）。
#[derive(Debug, Default, Clone)]
pub struct PromptAttachments {
    images: Vec<Value>,
    documents: Vec<Value>,
}

impl PromptAttachments {
    fn is_empty(&self) -> bool {
        self.images.is_empty() && self.documents.is_empty()
    }
}

fn parse_attachments(body: &Value) -> Result<PromptAttachments, String> {
    let mut parsed = PromptAttachments::default();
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
            // Node 的 `{ mimeType, data }`：键序就是构造顺序
            let mut image = serde_json::Map::new();
            image.insert("mimeType".to_owned(), Value::from(mime_type));
            image.insert("data".to_owned(), Value::from(data));
            parsed.images.push(Value::Object(image));
        }
    }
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
            // Node 的 `{ mimeType, data, name, pages? }`：name trim 后截 200 码元、缺省 document.pdf
            let mut document = serde_json::Map::new();
            document.insert("mimeType".to_owned(), Value::from(mime_type));
            document.insert("data".to_owned(), Value::from(data));
            document.insert("name".to_owned(), Value::from(document_name(item)));
            if let Some(pages) = crate::pdf_engine::read_pdf_page_count_from_base64(data) {
                document.insert("pages".to_owned(), Value::from(pages));
            }
            parsed.documents.push(Value::Object(document));
        }
    }
    Ok(parsed)
}

// ---------------------------------------------------------------------------
// provider（运行态注册表，`PUT /config/providers` 热替换）
// ---------------------------------------------------------------------------

/// Node 的 `activeProvider()`：见 `provider_registry::active_provider`。
fn active_provider() -> Option<Value> {
    crate::provider_registry::active_provider()
}

/// 从悬浮岛发消息时把目标会话切到配置的悬浮岛模型（对应 Node 的
/// `target.setActiveProvider(islandProviderId)`，`server.ts:3101`）。
///
/// 只在 provider 存在且未停用时生效；成功时按 `persistSessionSettings` 写进会话
/// `session_settings` 并触发 `model_switch` hook（source=user）。
fn apply_island_provider(session_path: &Path) {
    let Some(island_id) = RuntimeSettings::shared().island_provider() else {
        return;
    };
    let Some(provider) = crate::provider_registry::providers()
        .into_iter()
        .find(|provider| {
            provider.get("id").and_then(Value::as_str) == Some(island_id.as_str())
                && provider.get("enabled").and_then(Value::as_bool) != Some(false)
        })
    else {
        return;
    };
    let Ok(mut store) = SessionStore::load(session_path) else {
        return;
    };
    let before = turn_provider(&store);
    let session_id = store.id().unwrap_or_default();
    let approval = approval_mode(&store);
    let settings = crate::routes_session_settings::persist_settings(&approval, &provider);
    if store.append_session_settings(&settings).is_err() {
        return;
    }
    let _ = store.flush();
    let _ = store.close();
    crate::routes_session_settings::emit_model_switch(
        &session_id,
        before.as_ref(),
        Some(&provider),
        "user",
    );
}

/// `name.trim().slice(0, 200)`，空则 `document.pdf`（`server.ts:675`）。
fn document_name(item: &Value) -> String {
    let name = item
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default();
    let units: Vec<u16> = name.encode_utf16().take(200).collect();
    let sliced = String::from_utf16_lossy(&units);
    if sliced.is_empty() {
        "document.pdf".to_owned()
    } else {
        sliced
    }
}

/// `runtime.promptTooLarge`（`runtime.ts:10149`）：单条消息 + 附件是否已经放不进窗口。
///
/// 估算口径与 Node 同一个函数（`estimateMessageTokens`）；没有窗口（或窗口 <= 0）时不拦。
/// 输出预留用 `clampOutputTokens`，否则会被 1024 的安全余量误判。
fn prompt_too_large(
    provider: Option<&Value>,
    text: &str,
    attachments: &PromptAttachments,
) -> Option<meow_context::estimate::PromptTooLargeError> {
    let window = provider
        .and_then(|provider| provider.get("contextWindow"))
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    if window <= 0.0 {
        return None;
    }
    let provider = provider?;
    let mut message = serde_json::Map::new();
    message.insert("role".to_owned(), Value::String("user".to_owned()));
    message.insert("content".to_owned(), Value::String(text.to_owned()));
    if !attachments.images.is_empty() {
        message.insert(
            "images".to_owned(),
            Value::Array(attachments.images.clone()),
        );
    }
    if !attachments.documents.is_empty() {
        message.insert(
            "documents".to_owned(),
            Value::Array(attachments.documents.clone()),
        );
    }
    let input = meow_context::estimate::estimate_message_tokens(&Value::Object(message));
    let output = meow_context::budget::clamp_output_tokens(provider, input, None);
    if input + output + meow_context::CONTEXT_SAFETY_TOKENS > window {
        return Some(meow_context::estimate::PromptTooLargeError::new(
            input, output, window,
        ));
    }
    None
}

// ---------------------------------------------------------------------------
// 会话 actor
// ---------------------------------------------------------------------------

/// 一条排队项（Node `promptQueue` 的条目）。附件不进队列——Rust 的回合还不接附件。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueuedPrompt {
    pub id: String,
    pub text: String,
    /// 排队期间留在内存里的附件（Node 同样不把图片写进磁盘：进程退出就丢）
    pub images: Vec<Value>,
    pub documents: Vec<Value>,
}

/// 一条 prompt 的投递方式。
enum TurnJob {
    /// 直接起回合。`queue_id` 是 body 自带的：重发一条恢复的排队项时，`turn_start` 要带上
    /// 它的 id，磁盘上那条 `queued_prompt` 才会被判成已交付。
    Direct {
        queue_id: Option<String>,
        text: String,
        images: Vec<Value>,
        documents: Vec<Value>,
    },
    /// 会话忙时入的队；正文在 [`SessionQueue`] 里，轮到它时才起回合。
    Queued { id: String },
    /// 「继续子 Agent」：在父会话线程里跑一条合成的 `task mode="resume"` 调用。
    SubagentResume { agent_id: String, message: String },
    /// 后台子 Agent 完成：父会话线程统一落盘并广播。
    BackgroundDone {
        completion: Box<meow_core::turn::BackgroundCompletion>,
    },
    /// 后台标题生成完成：会话线程统一追加标题 / 用量并广播 `session_title`。
    GeneratedTitle {
        session_id: String,
        title: String,
        usages: Vec<meow_protocol::TokenUsage>,
        provider_id: String,
        model: String,
    },
    /// 后台记忆蒸馏完成：会话线程统一追加用量，并把 `[memory]` 通知挂到下一回合前注入。
    MemoryExtracted {
        session_id: String,
        usages: Vec<meow_protocol::TokenUsage>,
        provider_id: String,
        model: String,
        notice: Option<String>,
    },
}

/// 一条会话的排队状态：HTTP 线程与该会话的回合线程共享。
///
/// 对应 Node `AgentRuntime` 的 `promptQueue`：会话有回合在跑（或在通道里等着）时，新 prompt
/// 登记成排队项并以 `queued_prompt` 条目落盘；轮到它时 `turn_start` 带 `queueId`。进程重启后
/// 内存队列是空的，磁盘上没交付的条目由 `recoveredQueue` 读出来，等用户重发。
pub struct SessionQueue {
    /// 排队中的 prompt（先进先出；`queue/reorder` 调整顺序）。
    items: Mutex<std::collections::VecDeque<QueuedPrompt>>,
    /// 已投递、还没跑完的回合数：大于 0 表示会话忙。
    in_flight: std::sync::atomic::AtomicUsize,
    /// 代写槽：排队条目由会话线程写进会话文件（见 [`SpooledWrite`]）。
    spool: SessionWriteSpool,
    /// 上一回合以 error 结束时暂停自动交付；用户下次主动发消息时恢复。
    paused: std::sync::atomic::AtomicBool,
    /// 当前回合与「这次中止由插队触发」标记在同一把锁下切换：
    /// 插队移动队列项、置位并中止时，回合线程不能同时在开始/结束下一回合。
    turn: Mutex<TurnState>,
}

#[derive(Default)]
struct TurnState {
    /// 这条会话的回合线程正在跑一个回合（`/session/steer` 判定「有没有可插话的回合」）。
    running: bool,
    /// 正在跑的排队项 id；普通直接消息没有 queueId 时为空。
    running_id: Option<String>,
    /// 这次「中止」是插话引起的：跑完当前回合后保留队列，从队首继续。
    steer_pending: bool,
}

impl SessionQueue {
    fn new() -> Self {
        Self {
            items: Mutex::new(std::collections::VecDeque::new()),
            in_flight: std::sync::atomic::AtomicUsize::new(0),
            spool: SessionWriteSpool::default(),
            paused: std::sync::atomic::AtomicBool::new(false),
            turn: Mutex::new(TurnState::default()),
        }
    }

    fn begin_turn(&self, queue_id: Option<String>) {
        let mut turn = self
            .turn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        turn.running = true;
        turn.running_id = queue_id;
        turn.steer_pending = false;
    }

    fn finish_turn(&self, status: &str) {
        let mut turn = self
            .turn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let pending = std::mem::take(&mut turn.steer_pending);
        turn.running = false;
        turn.running_id = None;
        match (status, pending) {
            // 插话引起的中止要保留队列（队首就是刚插进来的那条）；
            // 用户点「停止」则按 Node 清空剩余排队项。清空仍在回合锁内，
            // 避免刚入队/插队的消息在 running 已置假后被一起清掉。
            ("aborted", false) => {
                self.clear("aborted");
                self.set_paused(false);
            }
            // 旧回合自然失败但用户已经要求插队：让新消息继续，不因旧失败卡住队列。
            ("error", false) => self.set_paused(true),
            _ => self.set_paused(false),
        }
    }

    pub(crate) fn running(&self) -> bool {
        self.turn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .running
    }

    /// 正在执行的排队项 id（由排队项启动的回合；普通直接消息为 `None`）。
    pub(crate) fn running_queue_id(&self) -> Option<String> {
        self.turn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .running_id
            .clone()
    }

    /// 还在代写槽里、尚未落盘的 `queued_prompt_removed`（队列已删、会话文件还没写）。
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

    /// `POST /session/steer`：把指定排队项移到队首，并在仍持有回合锁时中止当前回合。
    /// 中止动作放在锁内，避免当前回合刚好结束、下一回合已经启动却被误杀。
    pub(crate) fn steer(&self, id: &str, abort: impl FnOnce()) -> Result<(), String> {
        let mut turn = self
            .turn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut items = self
            .items
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if turn.running && turn.running_id.as_deref() == Some(id) {
            return Ok(());
        }
        let Some(index) = items.iter().position(|item| item.id == id) else {
            return Err("Queued prompt not found.".to_owned());
        };
        if !turn.running {
            return Err("No active turn to steer.".to_owned());
        }
        let item = items.remove(index).expect("index was just found");
        items.push_front(item);
        turn.steer_pending = true;
        abort();
        Ok(())
    }

    /// `POST /session/prompt { interrupt: true }` 的忙碌分支：新消息已入队，移到队首；
    /// 有回合在跑就中止它，没有（回合刚好收尾）则只排到队首，等线程取走。
    pub(crate) fn prioritize(&self, id: &str, abort: impl FnOnce()) {
        let mut turn = self
            .turn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut items = self
            .items
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(index) = items.iter().position(|item| item.id == id) else {
            return;
        };
        if turn.running && turn.running_id.as_deref() == Some(id) {
            return;
        }
        let item = items.remove(index).expect("index was just found");
        items.push_front(item);
        if turn.running {
            turn.steer_pending = true;
            abort();
        }
    }

    pub(crate) fn in_flight(&self) -> usize {
        self.in_flight.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn track(&self) {
        self.in_flight
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }

    fn untrack(&self) {
        self.in_flight
            .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }

    fn paused(&self) -> bool {
        self.paused.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn set_paused(&self, paused: bool) {
        self.paused
            .store(paused, std::sync::atomic::Ordering::SeqCst);
    }

    /// 清空队列（用户停止回合时）：逐条写 `queued_prompt_removed`，返回被清掉的条目。
    fn clear(&self, reason: &str) -> Vec<QueuedPrompt> {
        let removed: Vec<QueuedPrompt> = {
            let mut items = self
                .items
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            items.drain(..).collect()
        };
        for item in &removed {
            self.spool.push(SpooledWrite::QueuedPromptRemoved {
                queue_id: item.id.clone(),
                reason: reason.to_owned(),
            });
        }
        removed
    }

    /// `prompt()` 的入队分支（`runtime.ts:3549-3566`）：登记排队项并投递代写。
    /// 没给 `queueId` 时按 Node 的 `queueId ?? randomUUID()` 生成。返回它的 id。
    fn push(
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

    /// `queuedPrompts` getter（`runtime.ts:2426`）。
    pub fn snapshots(&self) -> Vec<QueuedPrompt> {
        self.items
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .cloned()
            .collect()
    }

    /// `removeQueuedPrompt`（`runtime.ts:3585`）：不在队列里返回 `false`。
    pub fn remove(&self, id: &str) -> bool {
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

    /// `reorderQueuedPrompt`（`runtime.ts:3594`）：把 `id` 移到 `before_id` 之前
    /// （`None` = 队尾）。锚点不在队列里时保持原样并返回 `false`。
    pub fn reorder(&self, id: &str, before_id: Option<&str>) -> bool {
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
        // 移走 `from` 之后，原本排在它后面的锚点下标减一
        let at = if to > from { to - 1 } else { to };
        items.insert(at, item);
        true
    }

    /// `editQueuedPrompt`（`runtime.ts:3606`）：原位替换正文；会话日志按 `queueId` 再追加
    /// 一条 `queued_prompt`（恢复时后一条覆盖前一条）。
    pub fn edit(&self, id: &str, text: &str) -> bool {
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

    /// 会话线程轮到一条排队项：把它取走。排队期间被移除的返回 `None`（不再执行）。
    fn take(&self, id: &str) -> Option<QueuedPrompt> {
        let mut items = self
            .items
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let index = items.iter().position(|item| item.id == id)?;
        items.remove(index)
    }

    /// 轮到一条排队项：取**队首**并登记为当前回合。队列的唤醒 job 只在入队时投递一次、
    /// 不随 `reorder` / `steer` 重发，所以执行顺序必须以队列本身为准；`take(id)` 只用于按 id 撤回。
    fn take_front(&self) -> Option<QueuedPrompt> {
        let mut turn = self
            .turn
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let item = self
            .items
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .pop_front()?;
        turn.running = true;
        turn.running_id = Some(item.id.clone());
        turn.steer_pending = false;
        Some(item)
    }
}

/// 每条会话的中止旗标：`POST /session/abort` 从这里拿。
///
/// 键是会话 id（Node 的 `runtime.current.session.id`）。条目在第一次跑回合时登记，
/// 之后一直保留——Node 的 runtime 也是常驻的，空闲时 `abort()` 是空操作但仍回 200。
fn aborts() -> &'static Mutex<HashMap<String, AbortFlag>> {
    static ABORTS: OnceLock<Mutex<HashMap<String, AbortFlag>>> = OnceLock::new();
    ABORTS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 每条会话的传输层取消信号（可换新：中止是一次性的，下一回合重新建）。
fn cancels() -> &'static Mutex<HashMap<String, Arc<Mutex<meow_providers::net::CancelToken>>>> {
    static CANCELS: OnceLock<Mutex<HashMap<String, Arc<Mutex<meow_providers::net::CancelToken>>>>> =
        OnceLock::new();
    CANCELS.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(crate) fn cancel_token_for(session_id: &str) -> Arc<Mutex<meow_providers::net::CancelToken>> {
    cancels()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .entry(session_id.to_owned())
        .or_insert_with(|| Arc::new(Mutex::new(meow_providers::net::CancelToken::new())))
        .clone()
}

/// 新回合开始：换一枚未取消的 token（上一次中止不能带进新回合）。
fn fresh_cancel_token(session_id: &str) -> meow_providers::net::CancelToken {
    let slot = cancel_token_for(session_id);
    let mut guard = slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    *guard = meow_providers::net::CancelToken::new();
    guard.clone()
}

/// 登记一条会话的中止旗标（回合线程启动时调用，重复登记覆盖）。
pub fn register_abort(session_id: &str, flag: AbortFlag) {
    aborts()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(session_id.to_owned(), flag);
}

/// 置位一条会话的中止旗标。返回 `false` 表示这个会话没在这个进程里跑过回合
/// （↔ Node 的 `resolveRuntime` 找不到 runtime → 404）。
pub fn abort_session(session_id: &str) -> bool {
    let hit = {
        let table = aborts()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match table.get(session_id) {
            Some(flag) => {
                flag.abort();
                true
            }
            None => false,
        }
    };
    // 中止正在进行的流式请求（Node 的 AbortSignal）；没跑过回合时只是空操作
    cancel_session(session_id);
    hit
}

/// 只取消传输层（不动中止旗标）：侧栏会话用它打断自己的流。
pub(crate) fn cancel_session(session_id: &str) {
    if let Some(token) = cancels()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(session_id)
    {
        token
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .cancel();
    }
}

/// 一条会话的会话线程句柄：投递入口 + 该会话的排队状态。
struct ActorHandle {
    tx: mpsc::Sender<TurnJob>,
    queue: Arc<SessionQueue>,
    /// 会话头里的 id：`/session` 的 runningSessionIds 按它报。
    session_id: Arc<Mutex<Option<String>>>,
}

/// 一条会话的入口。条目在进程生命周期内常驻；会话文件被删掉后重新建会话会得到新路径。
fn actors() -> &'static Mutex<HashMap<PathBuf, Arc<ActorHandle>>> {
    static ACTORS: OnceLock<Mutex<HashMap<PathBuf, Arc<ActorHandle>>>> = OnceLock::new();
    ACTORS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 当前正在跑回合的会话 id（`GET /session` 的 `runningSessionIds`）。
pub(crate) fn running_session_ids() -> Vec<String> {
    let table = actors()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut ids: Vec<String> = table
        .values()
        // Node `collectRunningSessionIds`：正在跑或有排队项的会话都算（暂停队列也算）。
        .filter(|handle| handle.queue.running() || !handle.queue.snapshots().is_empty())
        .filter_map(|handle| {
            handle
                .session_id
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone()
        })
        .collect();
    ids.sort();
    ids.dedup();
    ids
}

/// 某条会话的排队状态；这条会话在本进程里还没投递过 prompt 时是 `None`。
pub(crate) fn session_queue(path: &std::path::Path) -> Option<Arc<SessionQueue>> {
    actors()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(path)
        .map(|handle| handle.queue.clone())
}

/// 把一条「继续子 Agent」投进父会话的 actor（没有就现起一条）。
///
/// 返回 `false` 表示投递失败（actor 线程起不来 / 已退出），调用方不能假装成功。
pub(crate) fn submit_subagent_resume(
    events: Arc<EventHub>,
    approvals: Arc<ApprovalBroker>,
    parent_path: &Path,
    agent_id: &str,
    message: &str,
) -> bool {
    let mut table = actors()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let handle = table
        .entry(parent_path.to_path_buf())
        .or_insert_with(|| {
            Arc::new(spawn_actor(
                parent_path.to_path_buf(),
                events.clone(),
                approvals.clone(),
            ))
        })
        .clone();
    handle.queue.track();
    let job = TurnJob::SubagentResume {
        agent_id: agent_id.to_owned(),
        message: message.to_owned(),
    };
    match handle.tx.send(job) {
        Ok(()) => true,
        Err(_) => {
            handle.queue.untrack();
            table.remove(parent_path);
            false
        }
    }
}

/// 把一条 prompt 投进会话线程；同一会话按到达顺序串行，跨会话并行。
///
/// 会话忙（有回合在跑或在通道里等着）时走 Node `prompt()` 的入队分支：登记排队项、把
/// `queued_prompt` 交给会话线程落盘；否则直接起回合。
#[allow(clippy::too_many_arguments)]
fn enqueue(
    events: Arc<EventHub>,
    approvals: Arc<ApprovalBroker>,
    path: PathBuf,
    mut queue_id: Option<String>,
    mut text: String,
    mut images: Vec<Value>,
    mut documents: Vec<Value>,
    interrupt: bool,
) {
    let mut table = actors()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    for attempt in 0..2 {
        let fresh = table
            .entry(path.clone())
            .or_insert_with(|| {
                Arc::new(spawn_actor(path.clone(), events.clone(), approvals.clone()))
            })
            .clone();
        let resuming = fresh.queue.paused() && fresh.queue.in_flight() == 0;
        let job = submit(&fresh, queue_id, text, images, documents, interrupt);
        let direct = matches!(&job, TurnJob::Direct { .. });
        if direct && fresh.queue.paused() {
            fresh.queue.set_paused(false);
        }
        match fresh.tx.send(job) {
            Ok(()) => {
                // 上一回合失败后暂停的排队消息：用户这次主动发消息即恢复，按原顺序跟在后面。
                if direct && resuming {
                    for item in fresh.queue.snapshots() {
                        fresh.queue.track();
                        if fresh.tx.send(TurnJob::Queued { id: item.id }).is_err() {
                            fresh.queue.untrack();
                            break;
                        }
                    }
                }
                return;
            }
            // 线程已经退出（理论上只会在启动失败时发生）：撤掉这次登记，重建一次再投。
            Err(mpsc::SendError(returned)) if attempt == 0 => {
                let resend = take_for_resend(&fresh.queue, returned);
                fresh.queue.untrack();
                table.remove(&path);
                let Some(resend) = resend else {
                    return;
                };
                (queue_id, text, images, documents) = resend;
            }
            Err(_) => {
                eprintln!("[meow-server] turn actor for {} is gone", path.display());
                fresh.queue.untrack();
                return;
            }
        }
    }
}

/// 按会话忙闲决定投递方式，并登记在途计数。
fn submit(
    handle: &ActorHandle,
    queue_id: Option<String>,
    text: String,
    images: Vec<Value>,
    documents: Vec<Value>,
    interrupt: bool,
) -> TurnJob {
    let job = if handle.queue.in_flight() > 0 {
        let id = handle.queue.push(queue_id, text, images, documents);
        if interrupt {
            let session_id = handle
                .session_id
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone();
            handle.queue.prioritize(&id, || {
                if let Some(session_id) = session_id.as_deref() {
                    abort_session(session_id);
                    crate::turn_host::cancel_children_of(session_id);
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
            });
        }
        TurnJob::Queued { id }
    } else {
        TurnJob::Direct {
            queue_id,
            text,
            images,
            documents,
        }
    };
    handle.queue.track();
    job
}

/// 会话线程没接住这条投递：把还没执行的 prompt 原样取出来准备重投。排队期间已被
/// `queue/remove` 移除的返回 `None`（不必再投）。
type Resend = (Option<String>, String, Vec<Value>, Vec<Value>);

fn take_for_resend(queue: &SessionQueue, job: TurnJob) -> Option<Resend> {
    match job {
        TurnJob::Direct {
            queue_id,
            text,
            images,
            documents,
        } => Some((queue_id, text, images, documents)),
        TurnJob::Queued { id } => queue
            .take(&id)
            .map(|item| (Some(item.id), item.text, item.images, item.documents)),
        // 续聊不走排队项，没有可重投的正文。
        TurnJob::SubagentResume { .. } => None,
        // 后台结算不是投递，不会出现在重投路径里。
        TurnJob::BackgroundDone { .. } => None,
        // 标题生成结算也不是投递。
        TurnJob::GeneratedTitle { .. } => None,
        // 记忆蒸馏结算也不是投递。
        TurnJob::MemoryExtracted { .. } => None,
    }
}

fn session_has_title(store: &SessionStore) -> bool {
    store.entries().iter().any(|entry| {
        entry
            .get("type")
            .and_then(JsValue::as_string)
            .and_then(|kind| kind.to_utf8())
            .as_deref()
            == Some("title")
    })
}

/// Node 的 `stripReferenceHeader(text) || referenceLabel(text) || text`。
fn title_source_text(text: &str) -> String {
    let stripped = meow_mentions::strip_reference_header(text);
    if !stripped.is_empty() {
        return stripped;
    }
    let label = meow_mentions::reference_label(text);
    if !label.is_empty() {
        return label;
    }
    text.to_owned()
}

/// `runtime.auxProvider() ?? runtime.activeProvider()`：辅助模型优先，回落到会话当前模型。
fn title_provider(session_provider: &Value) -> Value {
    let active_id = session_provider
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default();
    crate::settings_bridge::utility_provider(
        &RuntimeSettings::shared(),
        &crate::provider_registry::providers(),
        active_id,
    )
    .unwrap_or_else(|| session_provider.clone())
}

/// 后台生成会话标题并广播（↔ `runtime.ts` 的 `spawnTitleGeneration`）。
///
/// 只在首条用户消息时调用（`session_has_title` 保证幂等）；失败静默放弃，不影响主对话。
/// 生成结果经 [`TurnJob::GeneratedTitle`] 回到会话线程写盘：`SessionStore` 只能有一个写者。
fn spawn_title_generation(
    session_id: String,
    user_text: String,
    session_provider: &Value,
    actor_tx: &mpsc::Sender<TurnJob>,
) {
    let provider = title_provider(session_provider);
    let provider_id = provider
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let model = provider
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let tx = actor_tx.clone();
    let spawned = std::thread::Builder::new()
        .name("meow-title".to_owned())
        .spawn(move || {
            let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                return;
            };
            let generated = runtime.block_on(async {
                let target = meow_providers::model_request::completion_url(
                    provider
                        .get("baseUrl")
                        .and_then(Value::as_str)
                        .unwrap_or_default(),
                    meow_providers::net::Protocol::parse(
                        provider.get("protocol").and_then(Value::as_str),
                    ),
                );
                let proxy = crate::settings_bridge::proxy_url(
                    &RuntimeSettings::shared(),
                    Some(&target),
                    &|name| std::env::var(name).ok(),
                );
                let transport = meow_providers::net::ReqwestTransport::new(proxy.as_deref())
                    .map_err(|error| error.to_string())?;
                let client = meow_providers::net::Client::new(std::sync::Arc::new(transport));
                let mut usages = Vec::new();
                let title = crate::title_generator::generate_session_title(
                    &client,
                    &provider,
                    &user_text,
                    &mut |usage| usages.push(usage.clone()),
                )
                .await?;
                Ok::<_, String>((title, usages))
            });
            match generated {
                Ok((title, usages)) => {
                    let _ = tx.send(TurnJob::GeneratedTitle {
                        session_id,
                        title,
                        usages,
                        provider_id,
                        model,
                    });
                }
                Err(error) => {
                    eprintln!("[meow-server] title generation for {session_id} failed: {error}");
                }
            }
        });
    if let Err(error) = spawned {
        eprintln!("[meow-server] failed to spawn the title generator: {error}");
    }
}

/// 回合收尾：会话还没有标题就生成（有后台子 Agent 时先记下，等它们结束再补）。
fn maybe_schedule_title(
    session: &HostSession,
    user_text: &str,
    provider: &Value,
    session_id: &str,
    runtime_state: &crate::turn_host::SharedRuntime,
    actor_tx: &mpsc::Sender<TurnJob>,
) {
    if session_has_title(session.store()) {
        return;
    }
    let source = title_source_text(user_text);
    if crate::turn_host::has_live_children(session_id) {
        runtime_state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .pending_title = Some(source);
        return;
    }
    runtime_state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .pending_title = None;
    spawn_title_generation(session_id.to_owned(), source, provider, actor_tx);
}

/// 后台子 Agent 结束后补发暂缓的标题生成（↔ `flushPendingTitle`）。
fn flush_pending_title(
    session: &HostSession,
    runtime_state: &crate::turn_host::SharedRuntime,
    actor_tx: &mpsc::Sender<TurnJob>,
) {
    let Ok(session_id) = session.id() else {
        return;
    };
    if session_has_title(session.store()) {
        runtime_state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .pending_title = None;
        return;
    }
    if crate::turn_host::has_live_children(&session_id) {
        return;
    }
    let pending = runtime_state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .pending_title
        .take();
    let Some(source) = pending else {
        return;
    };
    let Some(provider) = turn_provider(session.store()) else {
        return;
    };
    spawn_title_generation(session_id, source, &provider, actor_tx);
}

/// `appendUsage({ ...usage, source: "title", providerId, model })` 的条目形状。
fn title_usage_entry(
    usage: &meow_protocol::TokenUsage,
    provider_id: &str,
    model: &str,
) -> meow_session::json::JsValue {
    let mut object = meow_session::json::JsObject::new();
    if let Some(value) = usage.input_tokens {
        object.set("inputTokens", JsValue::from(value as f64));
    }
    if let Some(value) = usage.uncached_input_tokens {
        object.set("uncachedInputTokens", JsValue::from(value as f64));
    }
    if let Some(value) = usage.output_tokens {
        object.set("outputTokens", JsValue::from(value as f64));
    }
    if let Some(value) = usage.cache_read_tokens {
        object.set("cacheReadTokens", JsValue::from(value as f64));
    }
    if let Some(value) = usage.cache_write_tokens {
        object.set("cacheWriteTokens", JsValue::from(value as f64));
    }
    object.set("source", JsValue::from("title"));
    object.set("providerId", JsValue::from(provider_id));
    object.set("model", JsValue::from(model));
    JsValue::Object(object)
}

fn memory_usage_entry(
    usage: &meow_protocol::TokenUsage,
    provider_id: &str,
    model: &str,
) -> meow_session::json::JsValue {
    let mut object = meow_session::json::JsObject::new();
    if let Some(value) = usage.input_tokens {
        object.set("inputTokens", JsValue::from(value as f64));
    }
    if let Some(value) = usage.uncached_input_tokens {
        object.set("uncachedInputTokens", JsValue::from(value as f64));
    }
    if let Some(value) = usage.output_tokens {
        object.set("outputTokens", JsValue::from(value as f64));
    }
    if let Some(value) = usage.cache_read_tokens {
        object.set("cacheReadTokens", JsValue::from(value as f64));
    }
    if let Some(value) = usage.cache_write_tokens {
        object.set("cacheWriteTokens", JsValue::from(value as f64));
    }
    object.set("source", JsValue::from("memory"));
    object.set("providerId", JsValue::from(provider_id));
    object.set("model", JsValue::from(model));
    JsValue::Object(object)
}

/// `readMemoryDistillEnvDefault()`：`MEOWCODE_MEMORY_DISTILL` 缺省开，只有 `0`/`false` 关闭。
fn memory_distill_enabled() -> bool {
    match std::env::var("MEOWCODE_MEMORY_DISTILL") {
        Ok(raw) if !raw.trim().is_empty() => {
            let normalized = raw.trim().to_ascii_lowercase();
            normalized != "0" && normalized != "false"
        }
        _ => true,
    }
}

fn session_messages_for_memory(store: &SessionStore) -> Vec<Value> {
    store
        .entries()
        .iter()
        .filter(|entry| {
            entry
                .get("type")
                .and_then(JsValue::as_string)
                .and_then(|kind| kind.to_utf8())
                .as_deref()
                == Some("message")
        })
        .filter_map(|entry| entry.get("message"))
        .filter_map(|value| {
            let text = value.stringify()?;
            serde_json::from_str(&text).ok()
        })
        .collect()
}

/// 回合结束后的记忆蒸馏调度（↔ Node `scheduleMemoryExtraction`）。
///
/// 门槛全在这里：总开关、回合正常完成、游标以来有新的真实用户消息、模型本回合没有直接
/// 写过记忆；未达阈值只记回合计数，达到阈值后先推进游标再在后台线程发蒸馏请求。
fn schedule_memory_extraction(
    session: &HostSession,
    workspace: &str,
    session_provider: &Value,
    runtime_state: &crate::turn_host::SharedRuntime,
    actor_tx: &mpsc::Sender<TurnJob>,
    status: &str,
) {
    if !RuntimeSettings::shared().memory_enabled() || !memory_distill_enabled() {
        return;
    }
    if status != "completed" {
        return;
    }
    let Ok(session_id) = session.id() else {
        return;
    };
    let messages = session_messages_for_memory(session.store());
    let transcript = {
        let mut state = runtime_state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.memory_busy {
            return;
        }
        let messages_len = messages.len() as i64;
        let mut cursor = state.memory_cursor.unwrap_or(-1);
        if cursor < 0 || cursor > messages_len {
            cursor = crate::memory_extraction::last_real_user_message_index(&messages);
            if cursor < 0 {
                return;
            }
        }
        if !crate::memory_extraction::has_new_user_message(&messages, cursor) {
            return;
        }
        if crate::memory_extraction::wrote_memory_directly(&messages, cursor) {
            state.memory_cursor = Some(messages_len);
            state.memory_pending_turns = 0;
            return;
        }
        let transcript = crate::memory_extraction::serialize_messages(&messages[cursor as usize..]);
        if transcript.trim().is_empty() {
            state.memory_cursor = Some(messages_len);
            state.memory_pending_turns = 0;
            return;
        }
        let pending_turns = state.memory_pending_turns + 1;
        let transcript_tokens = meow_context::estimate::estimate_tokens(&transcript, None);
        if !crate::memory_extraction::should_extract_memory(pending_turns, transcript_tokens) {
            state.memory_pending_turns = pending_turns;
            return;
        }
        state.memory_pending_turns = 0;
        state.memory_cursor = Some(messages_len);
        state.memory_busy = true;
        transcript
    };
    let provider = title_provider(session_provider);
    let provider_id = provider
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let model = provider
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let workspace = std::path::PathBuf::from(workspace);
    let thread_state = runtime_state.clone();
    let tx = actor_tx.clone();
    let spawned = std::thread::Builder::new()
        .name("meow-memory".to_owned())
        .spawn(move || {
            let clear_busy = |state: &crate::turn_host::SharedRuntime| {
                state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .memory_busy = false;
            };
            let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                clear_busy(&thread_state);
                return;
            };
            let result = runtime.block_on(async {
                let target = meow_providers::model_request::completion_url(
                    provider
                        .get("baseUrl")
                        .and_then(Value::as_str)
                        .unwrap_or_default(),
                    meow_providers::net::Protocol::parse(
                        provider.get("protocol").and_then(Value::as_str),
                    ),
                );
                let proxy = crate::settings_bridge::proxy_url(
                    &RuntimeSettings::shared(),
                    Some(&target),
                    &|name| std::env::var(name).ok(),
                );
                let transport = meow_providers::net::ReqwestTransport::new(proxy.as_deref())
                    .map_err(|error| error.to_string())?;
                let client = meow_providers::net::Client::new(Arc::new(transport));
                let home = crate::tool_misc::default_home_dir();
                let manifest = crate::memory_extraction::collect_manifest(&workspace, &home);
                let today = crate::memory_extraction::today_utc();
                let mut usages = Vec::new();
                let ops = crate::memory_extraction::generate_memory_ops(
                    &client,
                    &provider,
                    &transcript,
                    &manifest,
                    &today,
                    &mut |usage| usages.push(usage.clone()),
                )
                .await?;
                let notice = if ops.is_empty() {
                    None
                } else {
                    let applied =
                        crate::memory_extraction::apply_memory_ops(&ops, &workspace, &home);
                    crate::memory_extraction::format_memory_notice(&applied)
                };
                Ok::<_, String>((usages, notice))
            });
            clear_busy(&thread_state);
            if let Ok((usages, notice)) = result
                && (!usages.is_empty() || notice.is_some())
            {
                let _ = tx.send(TurnJob::MemoryExtracted {
                    session_id,
                    usages,
                    provider_id,
                    model,
                    notice,
                });
            }
        });
    if let Err(error) = spawned {
        runtime_state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .memory_busy = false;
        eprintln!("[meow-server] failed to spawn the memory extraction worker: {error}");
    }
}

fn spawn_actor(
    path: PathBuf,
    events: Arc<EventHub>,
    approvals: Arc<ApprovalBroker>,
) -> ActorHandle {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let index = NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let (tx, rx) = mpsc::channel();
    let queue = Arc::new(SessionQueue::new());
    let label = format!("meow-turn-{index}");
    let actor_queue = queue.clone();
    let actor_tx = tx.clone();
    let session_id = Arc::new(Mutex::new(None));
    let actor_session_id = session_id.clone();
    if let Err(error) = std::thread::Builder::new().name(label).spawn(move || {
        actor_loop(
            path,
            events,
            approvals,
            actor_queue,
            actor_tx,
            actor_session_id,
            rx,
        )
    }) {
        eprintln!("[meow-server] failed to spawn a turn actor: {error}");
    }
    ActorHandle {
        tx,
        queue,
        session_id,
    }
}

fn actor_loop(
    path: PathBuf,
    events: Arc<EventHub>,
    approvals: Arc<ApprovalBroker>,
    queue: Arc<SessionQueue>,
    actor_tx: mpsc::Sender<TurnJob>,
    session_id_cell: Arc<Mutex<Option<String>>>,
    jobs: Receiver<TurnJob>,
) {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("[meow-server] failed to start the turn runtime: {error}");
            return;
        }
    };
    let mut session: Option<HostSession> = None;
    // 治理状态跨回合存活（Node 的 `AgentRuntime.workflow`）：admit 之后下一回合仍续同一张图。
    let mut governance: Option<Governance> = None;
    // runtime 级状态（Node 的 `AgentRuntime` 字段）：落盘 locator 表 + 压缩熔断计数。
    let runtime_state: crate::turn_host::SharedRuntime =
        std::sync::Arc::new(std::sync::Mutex::new(Default::default()));
    for job in jobs {
        if matches!(&job, TurnJob::Queued { .. }) && queue.paused() {
            queue.untrack();
            continue;
        }
        if session.is_none() {
            match load_recovered_session(&path) {
                Ok(loaded) => {
                    if let Ok(session_id) = loaded.id() {
                        let cwd = session_cwd(loaded.store()).unwrap_or_default();
                        crate::node_peer::emit_session_start(&session_id, &cwd);
                    }
                    session = Some(loaded);
                }
                Err(error) => {
                    eprintln!(
                        "[meow-server] cannot load session {} for a turn: {error}",
                        path.display()
                    );
                    queue.untrack();
                    continue;
                }
            }
        }
        let Some(loaded) = session.as_mut() else {
            queue.untrack();
            continue;
        };
        if let Ok(session_id) = loaded.id() {
            *session_id_cell
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(session_id);
        }
        // 外部设置路由（模型 / 模式 / 权限 / 标题）用临时 SessionStore 直接追加到文件：
        // 并入内存，否则本线程跨回合持有旧条目会看不到新设置。
        if let Err(error) = loaded.store_mut().sync_from_disk() {
            eprintln!("[meow-server] failed to sync the session from disk: {error}");
        }
        // 排队条目由本线程代写：挂上代写槽，先把回合之外积压的条目落盘
        // （会话刚加载、或上一轮结束后入队的）。
        loaded.store_mut().set_write_spool(queue.spool.clone());
        loaded.store_mut().drain_write_spool();
        // `task` 的子会话根：`this.sessionsDir`（会话文件都在这一层）。
        let sessions_dir = path.parent().map(Path::to_path_buf).unwrap_or_default();
        match job {
            TurnJob::Direct {
                queue_id,
                text,
                images,
                documents,
            } => {
                queue.begin_turn(queue_id.clone());
                let status = runtime.block_on(run_job(
                    loaded,
                    &events,
                    &approvals,
                    &mut governance,
                    &runtime_state,
                    &sessions_dir,
                    &actor_tx,
                    TurnInput::new(queue_id, text, images, documents),
                ));
                queue.finish_turn(status);
                // 回合结束/用户中止可能清空队列并投递 `queued_prompt_removed`；立刻落盘，
                // 避免退出进程后已清掉的项在重启时又变成「上次退出时还没发送」。
                loaded.store_mut().drain_write_spool();
                let _ = loaded.store_mut().flush();
            }
            TurnJob::Queued { .. } => {
                // 队列的唤醒 job 只在入队时投递一次；执行顺序以队列本身为准
                //（`reorder` / `steer` 改的是队列顺序，不会重发 job）。
                if let Some(item) = queue.take_front() {
                    let status = runtime.block_on(run_job(
                        loaded,
                        &events,
                        &approvals,
                        &mut governance,
                        &runtime_state,
                        &sessions_dir,
                        &actor_tx,
                        TurnInput::new(Some(item.id), item.text, item.images, item.documents),
                    ));
                    queue.finish_turn(status);
                    loaded.store_mut().drain_write_spool();
                    let _ = loaded.store_mut().flush();
                }
            }
            TurnJob::BackgroundDone { completion } => {
                if let Some(loaded) = session.as_mut() {
                    loaded.store_mut().set_write_spool(queue.spool.clone());
                    // `task stop` 先写了带 stoppedAt 的墓碑；后台完成条目后来居上时
                    // 必须把 stoppedAt 带上，否则 resume 会误判「还能续聊」。
                    let stopped_at = loaded
                        .store()
                        .subagents()
                        .iter()
                        .find(|summary| summary.agent_id == completion.agent_id)
                        .and_then(|summary| summary.stopped_at.clone());
                    let entry = match stopped_at {
                        Some(stopped_at) => {
                            let mut value: serde_json::Value = completion
                                .entry
                                .stringify()
                                .and_then(|text| serde_json::from_str(&text).ok())
                                .unwrap_or(serde_json::Value::Null);
                            if let Some(object) = value.as_object_mut() {
                                object.insert(
                                    "stoppedAt".to_owned(),
                                    serde_json::Value::String(stopped_at),
                                );
                            }
                            meow_session::json::JsValue::parse(&value.to_string())
                                .unwrap_or(completion.entry.clone())
                        }
                        None => completion.entry.clone(),
                    };
                    if loaded.store_mut().append_subagent(&entry).is_ok() {
                        let _ = loaded
                            .store_mut()
                            .append_context_note(completion.note.clone(), "subagent");
                        let _ = loaded.store_mut().flush();
                    }
                }
                crate::turn_host::forget_background_completion(&completion.agent_id);
                if let Some(loaded) = session.as_ref() {
                    flush_pending_title(loaded, &runtime_state, &actor_tx);
                }
                continue;
            }
            TurnJob::GeneratedTitle {
                session_id: target_session,
                title,
                usages,
                provider_id,
                model,
            } => {
                if let Some(loaded) = session.as_mut() {
                    if loaded.id().ok().as_deref() == Some(target_session.as_str()) {
                        for usage in &usages {
                            let _ = loaded.store_mut().append_usage(&title_usage_entry(
                                usage,
                                &provider_id,
                                &model,
                            ));
                        }
                        let appended = loaded.store_mut().append_title(title.as_str());
                        if appended.is_ok() {
                            let _ = loaded.store_mut().flush();
                        }
                        if appended.is_ok() {
                            let event = meow_events::MeowEvent::new(
                                meow_events::EventPayload::SessionTitle(
                                    meow_events::SessionTitle {
                                        session_id: target_session,
                                        title,
                                    },
                                ),
                            );
                            publish_event(&events, event, false);
                        }
                    }
                }
                continue;
            }
            TurnJob::MemoryExtracted {
                session_id: target_session,
                usages,
                provider_id,
                model,
                notice,
            } => {
                if let Some(loaded) = session.as_mut() {
                    if loaded.id().ok().as_deref() == Some(target_session.as_str()) {
                        for usage in &usages {
                            let _ = loaded.store_mut().append_usage(&memory_usage_entry(
                                usage,
                                &provider_id,
                                &model,
                            ));
                        }
                        if let Some(notice) = notice {
                            runtime_state
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner())
                                .memory_notice_pending = Some(notice);
                        }
                        let _ = loaded.store_mut().flush();
                    }
                }
                continue;
            }
            TurnJob::SubagentResume { agent_id, message } => {
                queue.begin_turn(None);
                runtime.block_on(run_subagent_resume_job(
                    loaded,
                    &events,
                    &approvals,
                    &runtime_state,
                    &sessions_dir,
                    &actor_tx,
                    &agent_id,
                    &message,
                ));
                queue.finish_turn("completed");
                loaded.store_mut().drain_write_spool();
                let _ = loaded.store_mut().flush();
            }
        }
        queue.untrack();
    }
    if let Some(mut loaded) = session.take() {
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
}

/// 打开会话并收尾上次进程留下的半截回合（Node 的 `switchSession` → `recoverSession`）。
///
/// 必须在跑第一个 job 之前：否则新回合会接在一个还开着的旧回合后面，历史里也会缺
/// tool 配对 / 半截回答。恢复失败就当作会话打不开（记日志、丢弃这个 job，下一次投递重试）。
fn load_recovered_session(path: &std::path::Path) -> Result<HostSession, SessionError> {
    let mut session = HostSession::load(path)?;
    let recovery = crate::session_actor::recover_host_session(&mut session)?;
    if recovery.recovered {
        eprintln!(
            "[meow-server] recovered session {}: {}",
            path.display(),
            recovery.actions.join(", ")
        );
    }
    Ok(session)
}

/// 取（或新建）一条会话的中止旗标并登记到进程表里。
fn abort_flag_for(session: &HostSession) -> AbortFlag {
    let session_id = session.id().unwrap_or_default();
    let flag = {
        let table = aborts()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        table.get(&session_id).cloned()
    };
    match flag {
        Some(flag) => flag,
        None => {
            let flag = AbortFlag::new();
            register_abort(&session_id, flag.clone());
            flag
        }
    }
}

/// 一个待执行的回合：正文、排队项 id 与内存里的附件。
struct TurnInput {
    queue_id: Option<String>,
    text: String,
    images: Vec<Value>,
    documents: Vec<Value>,
}

impl TurnInput {
    fn new(
        queue_id: Option<String>,
        text: String,
        images: Vec<Value>,
        documents: Vec<Value>,
    ) -> Self {
        Self {
            queue_id,
            text,
            images,
            documents,
        }
    }
}

/// 把 core 的强类型事件按线上 JSON 形状广播（与 `ServerTurnHost::emit` 同一口径）。
fn publish_event(events: &EventHub, event: meow_events::MeowEvent, side: bool) {
    if let Ok(mut value) = serde_json::from_str::<Value>(&event.to_json_string()) {
        if side && let Some(object) = value.as_object_mut() {
            object.insert("side".to_owned(), Value::Bool(true));
        }
        events.publish(&value);
    }
}

/// 回合还没真正跑起来就失败（无 provider / transport 建不起来 / 无 cwd）。
///
/// 路由已经回过 202，所以这里必须把「用户消息 + turn_start + turn_end(error)」落盘，
/// 并广播 error / turn_complete；否则界面会永远停在「运行中」，用户也不知道原因。
#[allow(clippy::too_many_arguments)]
pub(crate) fn reject_turn(
    session: &mut HostSession,
    events: &Arc<EventHub>,
    text: &str,
    queue_id: Option<&str>,
    images: &[Value],
    documents: &[Value],
    provider: Option<&Value>,
    reason: &str,
    side: bool,
) {
    let Ok(session_id) = session.id() else {
        eprintln!("[meow-server] rejecting a turn without a session id: {reason}");
        return;
    };
    let mut ids = RandomIds::default();
    let turn_id = ids.next_uuid();
    let mut clock = meow_session::SystemClock;
    let approval_mode = approval_mode(session.store());
    let provider_id = provider
        .and_then(|value| value.get("id"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let model = provider
        .and_then(|value| value.get("model"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let checkpoint_id = {
        let mut log = meow_core::SessionLog::new(session.store_mut());
        let checkpoint = log.checkpoint(&turn_id, text).ok().map(|item| item.id);
        let _ = log.turn_start(&meow_core::TurnStartInput {
            turn_id: &turn_id,
            text: if queue_id.is_some() { None } else { Some(text) },
            queued_id: queue_id,
            provider_id: &provider_id,
            model: &model,
            approval_mode: &approval_mode,
        });
        let _ = log.user_message_with(text, images, documents);
        let _ = log.turn_end(&turn_id, "error", Some(reason));
        let _ = log.flush();
        checkpoint
    };
    publish_event(
        events,
        meow_events::MeowEvent::new(meow_events::EventPayload::ErrorEvent(
            meow_events::ErrorEvent {
                session_id: session_id.clone(),
                message: reason.to_owned(),
            },
        )),
        side,
    );
    publish_event(
        events,
        meow_core::events::turn_complete(
            &session_id,
            meow_events::TurnStatus::Error,
            &turn_id,
            0.0,
            &clock.now_iso(),
            None,
            None,
            checkpoint_id.as_deref(),
            false,
        ),
        side,
    );
    eprintln!("[meow-server] turn for {session_id} rejected: {reason}");
}

#[allow(clippy::too_many_arguments)]
async fn run_job(
    session: &mut HostSession,
    events: &Arc<EventHub>,
    approvals: &Arc<ApprovalBroker>,
    governance: &mut Option<Governance>,
    runtime_state: &crate::turn_host::SharedRuntime,
    sessions_dir: &std::path::Path,
    actor_tx: &mpsc::Sender<TurnJob>,
    input: TurnInput,
) -> &'static str {
    let TurnInput {
        queue_id,
        text,
        images,
        documents,
    } = input;
    // 交互审批：回合线程阻塞等 /approval/response，中止旗标同时交给工具执行面。
    // 旗标按会话常驻（`POST /session/abort` 要在另一条线程上把它置位），每回合开跑前复位。
    let abort = abort_flag_for(session);
    abort.reset();
    let policy = InteractiveApproval::new(approvals.clone(), abort.clone());
    let Ok(session_id) = session.id() else {
        eprintln!("[meow-server] session header has no id; dropping the turn");
        return "error";
    };
    // 「停止」要能打断正在进行的流：本轮换新 token，/session/abort 置位后传输层立刻返回
    let cancel = fresh_cancel_token(&session_id);
    // 与 Node 一样：没有可用 provider 时 `prompt()` 的 Promise 直接拒绝，路由已经回过 202。
    // 但这里必须落一条失败的 `turn_end` 并广播 error/turn_complete：只打日志会让界面
    // 永远停在「运行中」，用户还不知道是配置问题。
    let Some(provider) = turn_provider(session.store()) else {
        let reason = conversation_provider_error(session.store());
        reject_turn(
            session,
            events,
            &text,
            queue_id.as_deref(),
            &images,
            &documents,
            None,
            &reason,
            false,
        );
        return "error";
    };
    // `task` 生产装配：档位 / 并发上限 / 角色 / 子会话目录（见 task_runtime 模块文档）。
    let task_runtime =
        crate::task_runtime::production(session.store(), sessions_dir, provider.clone());
    // 主模型 transport：代理每次起回合读当前 `RuntimeSettings`（`PUT /config/proxy` 后下一
    // 回合生效；Node 的 dispatcher 也是下一次请求生效）。这是 `meow-providers` 的
    // transport 构造点，env 只在 RuntimeSettings 构造时作初值。
    let target = meow_providers::model_request::completion_url(
        provider
            .get("baseUrl")
            .and_then(Value::as_str)
            .unwrap_or_default(),
        meow_providers::net::Protocol::parse(provider.get("protocol").and_then(Value::as_str)),
    );
    let proxy =
        crate::settings_bridge::proxy_url(&RuntimeSettings::shared(), Some(&target), &|name| {
            std::env::var(name).ok()
        });
    let transport = match meow_providers::net::ReqwestTransport::new(proxy.as_deref()) {
        Ok(transport) => transport,
        Err(error) => {
            reject_turn(
                session,
                events,
                &text,
                queue_id.as_deref(),
                &images,
                &documents,
                Some(&provider),
                &format!("Model transport is unavailable: {error}"),
                false,
            );
            return "error";
        }
    };
    let context_usage_cell: crate::turn_host::ContextUsageCell =
        std::sync::Arc::new(std::sync::Mutex::new(None));
    let manual_compaction = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let host = ServerTurnHost::with_client(
        events.clone(),
        meow_providers::net::Client::new(Arc::new(transport)),
    )
    .with_abort(abort)
    .with_cancel_token(cancel)
    .with_approval(Box::new(policy))
    .with_runtime(runtime_state.clone())
    .with_chat_mode(&chat_mode(session.store()))
    .with_approval_mode(&approval_mode(session.store()))
    .with_task_runtime(task_runtime.clone())
    .with_session_id(&session_id)
    .with_context_usage_cell(context_usage_cell.clone())
    .with_manual_compaction_cell(manual_compaction.clone())
    .with_background_context(crate::turn_host::BackgroundContext {
        approvals: approvals.clone(),
        runtime_state: runtime_state.clone(),
        sink: {
            let tx = actor_tx.clone();
            Arc::new(move |completion| {
                let _ = tx.send(TurnJob::BackgroundDone {
                    completion: Box::new(completion),
                });
            })
        },
        foreground: false,
    });
    let mut approval_mode = approval_mode(session.store());
    let Some(workspace) = session_cwd(session.store()) else {
        reject_turn(
            session,
            events,
            &text,
            queue_id.as_deref(),
            &images,
            &documents,
            Some(&provider),
            &format!(
                "Session {session_id} has no working directory. Reopen the session with a valid cwd and retry."
            ),
            false,
        );
        return "error";
    };
    // 治理状态活在 actor 循环里（Node 的 runtime 常驻、`workflow` 跨回合；这里的宿主每回合
    // 重建，所以回合开始时交给宿主、结束时取回）。模式 = `options.governance ?? "goal"`
    // （server.ts 从不传）；chat mode / 架构图从会话文件恢复（`/session/mode` 等切档路由仍在
    // Node，但两侧经盘上一致）。架构图每回合重载（Node 的 `harness_changed` → `refreshHarness`
    // 与切档后的重装）：run 活跃时 `set_harness` 拒绝替换，等下一回合生效。
    if governance.is_none() {
        *governance = Some(new_governance(session.store(), Path::new(&workspace)));
    } else if let Some(governance) = governance.as_mut() {
        refresh_governance_harness(governance, session.store(), Path::new(&workspace));
    }
    let live_chat_mode = chat_mode(session.store());
    governance
        .as_mut()
        .expect("governance was just constructed")
        .set_chat_mode(live_chat_mode);
    let harness_tools = governance
        .as_ref()
        .and_then(|governance| governance.root_agent_tools())
        .map(<[String]>::to_vec);
    rearm_completed_run(
        governance
            .as_mut()
            .expect("governance was just constructed"),
    );
    let mut host = host
        .with_governance(governance.take().expect("governance was just constructed"))
        .with_workspace(&workspace);
    // 语色：Node `runTurn` → `ensureSpeechStyleContext`（`runtime.ts:4602`、`:10038-10060`）。
    // 选择「回合开始时追加」而不是「PUT 时落盘」：Node 的 PUT 只改 runtime 字段，注记是
    // 回合边界按历史去重后 `appendContextNote(..., "style")` 的。这里同样先比对历史，再落
    // `context_note("style")`，并把文本放到本回合消息尾部（Node 的 effectiveMessages 会把
    // 该条目投影成 user 消息；Rust 的 history_messages 不重建 context_note，所以手工补这一条）。
    let settings = RuntimeSettings::shared();
    let speech_note =
        crate::settings_bridge::speech_style_turn(&settings, session.store().entries());
    if let Some((note, persist)) = speech_note {
        if persist {
            if let Err(error) = session.store_mut().append_context_note(note, "style") {
                eprintln!("[meow-server] failed to append the speech style note: {error}");
            }
        }
    }
    // 模式注记同理：压缩后旧注记不在有效历史里，回合开始补一条（`ensureModeContext`）。
    crate::routes_session_settings::ensure_mode_context(session.store_mut());
    // 工具结果能否带图片 / PDF 文档块：按本回合实际使用的 provider 模态注入，
    // 与 Node `toolVisionEnabled()` / `toolPdfEnabled()` 同口径。
    let vision = accepts_images(Some(&provider));
    let pdf_documents = accepts_pdf(Some(&provider));
    let mut text = text;
    if let Some(hook) = crate::node_peer::run_hook(
        "prompt_submit",
        serde_json::json!({ "hook": "prompt_submit", "sessionId": session_id, "text": text }),
        crate::node_peer::hook_context(&approval_mode, &chat_mode(session.store())),
    ) {
        if let Some(rewritten) = hook.get("text").and_then(Value::as_str) {
            text = rewritten.to_owned();
        }
        if hook.get("block").and_then(Value::as_bool) == Some(true) {
            let reason = hook
                .get("reason")
                .and_then(Value::as_str)
                .map(|reason| format!("Prompt blocked by plugin: {reason}"))
                .unwrap_or_else(|| "Prompt blocked by plugin.".to_owned());
            reject_turn(
                session,
                events,
                &text,
                queue_id.as_deref(),
                &images,
                &documents,
                Some(&provider),
                &reason,
                false,
            );
            return "error";
        }
    }
    // 技能引用回合不受会话权限模式约束（/plan 除外）：技能里的写文件 / 命令直接执行。
    if chat_mode(session.store()) != "plan" && meow_mentions::has_skill_reference(&text) {
        approval_mode = "full".to_owned();
    }
    let turn_id = host.next_uuid();
    let mut plugin_notes: Vec<String> = Vec::new();
    if let Some(hook) = crate::node_peer::run_hook(
        "context_inject",
        serde_json::json!({
            "hook": "context_inject",
            "sessionId": session_id,
            "turnId": turn_id,
            "text": text,
            "phase": "turn_start",
        }),
        crate::node_peer::hook_context(&approval_mode, &chat_mode(session.store())),
    ) {
        for note in hook
            .get("notes")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if let Some(note) = note.as_str().filter(|note| !note.trim().is_empty()) {
                plugin_notes.push(note.to_owned());
                let _ = session
                    .store_mut()
                    .append_context_note(note.to_owned(), "plugin");
            }
        }
    }
    // @文件 / 附件内容预注入：与 Node runtime 的 buildFileMentionContext 同口径，
    // 把文件内容伪装成一次 read_file 结果作为 context_note(source="file") 落盘并随本轮发送。
    let history_before_file = history_messages(session.store());
    let injected_paths = crate::file_mentions::injected_paths_from_messages(&history_before_file);
    let file_context = crate::file_mentions::build_turn_mention_context(
        runtime_state,
        Path::new(&workspace),
        &text,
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
            eprintln!("[meow-server] failed to append the file mention note: {error}");
        }
    }
    // 记忆蒸馏通知（`[memory] ...`）：后台蒸馏完成后的下一条用户请求前注入 in-history
    // context_note（不上聊天时间线，也不改 system）。
    let memory_notice = runtime_state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .memory_notice_pending
        .take();
    if let Some(note) = memory_notice {
        if let Err(error) = session.store_mut().append_context_note(note, "file") {
            eprintln!("[meow-server] failed to append the memory notice: {error}");
        } else {
            let _ = session.store_mut().flush();
        }
    }
    let history = history_messages(session.store());
    let plan = TurnPlan {
        session_id: session_id.clone(),
        turn_id,
        text,
        queue_id,
        provider,
        // 主路径投影（`runtime.ts:4797` 的 `projectForMainPath`）：旧截图 / 文档按滞回线裁掉，
        // 只改「发给模型的这一份」，不动落盘历史。
        // 系统消息在前、历史在后（Node 的 `initialMessages` = systemMessages + effectiveMessages）
        messages: system_messages(
            session.store(),
            Path::new(&workspace),
            &crate::tool_misc::default_home_dir(),
            &approval_mode,
        )
        .into_iter()
        .chain(meow_context::project_for_main_path(&history))
        .collect(),
        // 工具目录经宿主追加：治理开启挂 admit（`runtime.ts:2169` 的
        // `[...base, admitToolDefinition]`）；接上 MCP 后动态定义也走这一条路。
        tools: {
            let profile_tools = task_runtime.profile_tools.as_deref();
            let mut tools = host.tools(crate::task_runtime::tool_catalog_with_task(&task_runtime));
            // 插件动态工具排最后（`runtime.ts:2193-2196`，admit / MCP 之后），同样受档位约束
            tools.extend(plugin_tool_definitions().into_iter().filter(|tool| {
                crate::task_runtime::profile_allows_name(
                    profile_tools,
                    crate::task_runtime::tool_name(tool),
                )
            }));
            tools
        },
        approval_mode: approval_mode.clone(),
        workspace: Some(workspace.clone()),
        images,
        documents,
    };
    let read_roots = crate::turn_host::attachment_read_roots(&plan.messages, &plan.text);
    let profile_label = crate::task_runtime::profile_runtime(session.store()).id;
    let available_tools: Vec<String> = plan
        .tools
        .iter()
        .map(|tool| crate::task_runtime::tool_name(tool).to_owned())
        .collect();
    let runner = host
        .runner(&workspace, &approval_mode)
        .with_chat_mode(&chat_mode(session.store()))
        .with_profile_tools(
            task_runtime.profile_tools.clone(),
            profile_label,
            available_tools,
        )
        .with_harness_tools(harness_tools)
        .with_web_provider(&plan.provider, Some(&plan.text))
        .with_session_id(&plan.session_id)
        .with_vision(vision)
        .with_pdf_documents(pdf_documents)
        .with_extra_read_roots(read_roots)
        .with_session_search(sessions_dir, Some(plan.session_id.clone()))
        .with_context_usage_cell(context_usage_cell.clone())
        .with_context_compaction_request(manual_compaction.clone())
        .with_write_spool(session.store().write_spool())
        .with_remote_jobs_if_configured();
    let _ = crate::node_peer::run_hook(
        "turn_start",
        serde_json::json!({
            "hook": "turn_start",
            "sessionId": plan.session_id,
            "turnId": plan.turn_id,
            "text": plan.text,
        }),
        crate::node_peer::hook_context(&approval_mode, &chat_mode(session.store())),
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
        crate::node_peer::hook_context(&approval_mode, &chat_mode(session.store())),
    );
    // 治理状态交回 actor 循环：admit 之后下一回合仍续同一张图
    *governance = host.take_governance();
    if let Err(error) = session.store_mut().flush() {
        eprintln!("[meow-server] failed to flush the session: {error}");
    }
    // 标题生成放在回合结束后：首条用户消息生成一次；后台子 Agent 还活着时先记下，等它们结束再补。
    maybe_schedule_title(
        session,
        &plan.text,
        &plan.provider,
        &session_id,
        runtime_state,
        actor_tx,
    );
    schedule_memory_extraction(
        session,
        &workspace,
        &plan.provider,
        runtime_state,
        actor_tx,
        outcome.status,
    );
    if outcome.status != "completed" {
        eprintln!(
            "[meow-server] turn {} ended with {}{}",
            plan.turn_id,
            outcome.status,
            outcome
                .error
                .as_deref()
                .map(|error| format!(": {error}"))
                .unwrap_or_default()
        );
    }
    outcome.status
}

/// 续聊一个已结束的子 Agent：装配与 [`run_job`] 同源，直接以合成 `task` 调用进 core。
#[allow(clippy::too_many_arguments)]
async fn run_subagent_resume_job(
    session: &mut HostSession,
    events: &Arc<EventHub>,
    approvals: &Arc<ApprovalBroker>,
    runtime_state: &crate::turn_host::SharedRuntime,
    sessions_dir: &std::path::Path,
    actor_tx: &mpsc::Sender<TurnJob>,
    agent_id: &str,
    message: &str,
) {
    let abort = abort_flag_for(session);
    abort.reset();
    let policy = InteractiveApproval::new(approvals.clone(), abort.clone());
    let Ok(session_id) = session.id() else {
        eprintln!("[meow-server] session header has no id; dropping the subagent resume");
        return;
    };
    let cancel = fresh_cancel_token(&session_id);
    let Some(provider) = turn_provider(session.store()) else {
        eprintln!(
            "[meow-server] subagent resume for {agent_id} skipped: {}",
            conversation_provider_error(session.store())
        );
        return;
    };
    let task_runtime =
        crate::task_runtime::production(session.store(), sessions_dir, provider.clone());
    let config = task_runtime.config.clone();
    let target = meow_providers::model_request::completion_url(
        provider
            .get("baseUrl")
            .and_then(Value::as_str)
            .unwrap_or_default(),
        meow_providers::net::Protocol::parse(provider.get("protocol").and_then(Value::as_str)),
    );
    let proxy =
        crate::settings_bridge::proxy_url(&RuntimeSettings::shared(), Some(&target), &|name| {
            std::env::var(name).ok()
        });
    let transport = match meow_providers::net::ReqwestTransport::new(proxy.as_deref()) {
        Ok(transport) => transport,
        Err(error) => {
            eprintln!("[meow-server] subagent resume transport is unavailable: {error}");
            return;
        }
    };
    let context_usage_cell: crate::turn_host::ContextUsageCell =
        std::sync::Arc::new(std::sync::Mutex::new(None));
    let manual_compaction = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let host = ServerTurnHost::with_client(
        events.clone(),
        meow_providers::net::Client::new(Arc::new(transport)),
    )
    .with_abort(abort)
    .with_cancel_token(cancel)
    .with_approval(Box::new(policy))
    .with_runtime(runtime_state.clone())
    .with_chat_mode(&chat_mode(session.store()))
    .with_approval_mode(&approval_mode(session.store()))
    .with_task_runtime(task_runtime)
    .with_session_id(&session_id)
    .with_context_usage_cell(context_usage_cell.clone())
    .with_manual_compaction_cell(manual_compaction.clone())
    .with_background_context(crate::turn_host::BackgroundContext {
        approvals: approvals.clone(),
        runtime_state: runtime_state.clone(),
        sink: {
            let tx = actor_tx.clone();
            Arc::new(move |completion| {
                let _ = tx.send(TurnJob::BackgroundDone {
                    completion: Box::new(completion),
                });
            })
        },
        foreground: false,
    });
    let approval_mode = approval_mode(session.store());
    let Some(workspace) = session_cwd(session.store()) else {
        eprintln!("[meow-server] session {session_id} has no cwd; dropping the subagent resume");
        return;
    };
    let mut host = host.with_workspace(&workspace);
    let call_id = host.next_uuid();
    let mut arguments = Map::new();
    arguments.insert("mode".to_owned(), Value::from("resume"));
    arguments.insert("agent_id".to_owned(), Value::from(agent_id));
    arguments.insert("prompt".to_owned(), Value::from(message));
    // `validate_task_input` 要求 resume 带非空 description；实际描述取自子转录头。
    arguments.insert("description".to_owned(), Value::from(message));
    let call = ToolCallInput {
        id: call_id.clone(),
        name: "task".to_owned(),
        arguments: Value::Object(arguments).to_string(),
    };
    let vision = accepts_images(Some(&provider));
    let pdf_documents = accepts_pdf(Some(&provider));
    let plan = TurnPlan {
        session_id,
        turn_id: call_id,
        queue_id: None,
        text: String::new(),
        provider,
        messages: Vec::new(),
        tools: Vec::new(),
        approval_mode: approval_mode.clone(),
        workspace: Some(workspace.clone()),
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
    let read_roots = crate::turn_host::attachment_read_roots(&plan.messages, &plan.text);
    let runner = host
        .runner(&workspace, &approval_mode)
        .with_chat_mode(&chat_mode(session.store()))
        .with_web_provider(&plan.provider, Some(message))
        .with_session_id(&plan.session_id)
        .with_vision(vision)
        .with_pdf_documents(pdf_documents)
        .with_extra_read_roots(read_roots)
        .with_session_search(sessions_dir, Some(plan.session_id.clone()))
        .with_context_usage_cell(context_usage_cell.clone())
        .with_context_compaction_request(manual_compaction.clone())
        .with_write_spool(session.store().write_spool())
        .with_remote_jobs_if_configured();
    let mut log = meow_core::SessionLog::new(session.store_mut());
    let outcome = meow_core::turn::run_task_call(
        &mut host,
        &mut log,
        &runner,
        &plan,
        &config,
        &mut task_state,
        &call,
        false,
    )
    .await
    .map(meow_core::turn::TaskCallOutcome::into_done);
    if let Err(error) = log.flush() {
        eprintln!("[meow-server] failed to flush the session: {error}");
    }
    match outcome {
        Ok(result) if !result.ok => eprintln!(
            "[meow-server] subagent resume for {agent_id} failed: {}",
            result.output
        ),
        Err(error) => eprintln!("[meow-server] subagent resume for {agent_id} failed: {error}"),
        Ok(_) => {}
    }
}

/// 会话头里的 `cwd`（`path.resolve` 过的绝对路径）。
fn session_cwd(store: &SessionStore) -> Option<String> {
    store
        .entries()
        .first()
        .and_then(|header| header.get("cwd"))
        .and_then(JsValue::as_string)
        .map(JsString::to_string_lossy)
}

/// 最后一条 `session_settings.approvalMode`（Node 每次切换都会落盘）；没有就是 `auto`。
fn approval_mode(store: &SessionStore) -> String {
    for entry in store.entries().iter().rev() {
        let is_settings = entry
            .get("type")
            .and_then(JsValue::as_string)
            .map(JsString::to_string_lossy)
            .as_deref()
            == Some("session_settings");
        if !is_settings {
            continue;
        }
        if let Some(mode) = entry
            .get("approvalMode")
            .and_then(JsValue::as_string)
            .map(JsString::to_string_lossy)
        {
            return normalize_approval_mode(&mode);
        }
    }
    "auto".to_owned()
}

fn normalize_approval_mode(value: &str) -> String {
    match value {
        "default" => "ask",
        "read-only" | "ask" | "auto" | "full" => value,
        _ => "auto",
    }
    .to_owned()
}

/// `session.sessionSettings.<key>`：最后一条带这个键的 `session_settings` 条目里的字符串值。
///
/// Node 的 `appendSessionSettings` 每次切换都追加一条、只写变化的键，恢复时取「最后一条
/// 含该键的值」（`session-recovery.ts:214-224`）。带空串的键也算数——空串是显式的
/// 「跟随档位」，要能覆盖更早的选择。
fn last_setting(store: &SessionStore, key: &str) -> Option<String> {
    last_setting_in(store.entries(), key)
}

/// 本会话记住的模型选择：`session_settings` 里最后一条 `providerId` + `model` +
/// `reasoningEffort`。每条对话自己的模型，不跟别的会话切换走。
fn session_provider_from(entries: &[JsValue]) -> Option<Value> {
    let stored = last_setting_in(entries, "providerId")?;
    let mut provider = crate::provider_registry::providers()
        .into_iter()
        .find(|provider| provider.get("id").and_then(Value::as_str) == Some(stored.as_str()))?;
    let object = provider.as_object_mut()?;
    if let Some(model) = last_setting_in(entries, "model").filter(|model| !model.is_empty()) {
        object.insert("model".to_owned(), Value::from(model));
    }
    match last_setting_in(entries, "reasoningEffort") {
        Some(effort) if !effort.is_empty() => {
            object.insert("reasoningEffort".to_owned(), Value::from(effort));
        }
        Some(_) => {
            object.remove("reasoningEffort");
        }
        None => {}
    }
    Some(provider)
}

/// 回合实际使用的服务商：会话里记住的优先，没有才用运行时激活项。
///
/// 会话记住了 providerId 但该服务商已被删除时**不回落**到激活项：那会把旧对话
/// 悄悄路由到另一个模型（用户删除 howtofix 后跑到了 ZCode 就是这样）。
fn turn_provider(store: &SessionStore) -> Option<Value> {
    provider_for_entries(store.entries())
}

/// 与 [`turn_provider`] 同口径，但直接吃条目切片（`/session/context`、compact、review
/// 等只有条目、没有当前 actor 的 store 的路由共用）。
pub(crate) fn provider_for_entries(entries: &[JsValue]) -> Option<Value> {
    match last_setting_in(entries, "providerId") {
        Some(_) => session_provider_from(entries),
        None => active_provider(),
    }
}

/// 回合拿不到服务商时的可读原因：区分「从没配过」与「这条对话的模型被删了」。
pub(crate) fn conversation_provider_error(store: &SessionStore) -> String {
    match (
        last_setting(store, "providerId"),
        last_setting(store, "model"),
    ) {
        (Some(id), model) => format!(
            "This conversation's model provider is no longer configured (provider {id}{}). Open Settings → Models and choose a model for this conversation.",
            model
                .filter(|model| !model.is_empty())
                .map(|model| format!(", model {model}"))
                .unwrap_or_default()
        ),
        _ => "No configured model provider. Open Settings → Models and add one, then retry."
            .to_owned(),
    }
}

/// 同一套口径，但直接吃条目切片（`/session/context` 只有条目、没有 store）。
fn last_setting_in(entries: &[JsValue], key: &str) -> Option<String> {
    entries.iter().rev().find_map(|entry| {
        let is_settings = entry
            .get("type")
            .and_then(JsValue::as_string)
            .map(JsString::to_string_lossy)
            .as_deref()
            == Some("session_settings");
        if !is_settings {
            return None;
        }
        entry
            .get(key)
            .and_then(JsValue::as_string)
            .map(JsString::to_string_lossy)
    })
}

/// `approvalMode` 的条目版（缺省 `auto`，与 Node 的新 runtime 一致）。
pub(crate) fn approval_mode_from(entries: &[JsValue]) -> String {
    last_setting_in(entries, "approvalMode").unwrap_or_else(|| "auto".to_owned())
}

/// 会话模式 `session_settings.mode`（`setSessionMode` 落盘、切会话恢复）；没有就是 `default`。
///
/// 治理的 `governanceApplies()` 用它：goal 模式下门禁才武装（`runtime.ts:5353-5357`）。
pub(crate) fn chat_mode(store: &SessionStore) -> String {
    match last_setting(store, "mode").as_deref() {
        Some(mode @ ("plan" | "goal")) => mode.to_owned(),
        _ => "default".to_owned(),
    }
}

/// 当前生效的架构图 id：`harnessArchitecture || agentProfile`（`runtime.ts:2899`）。
///
/// 两者都由 `session_settings` 落盘：自定义架构写 `harnessArchitecture`（取消时写空串），
/// 档位写 `agentProfile`（非法值回落 `standard`，`agent-profiles.ts:179`）。
fn harness_architecture_id(store: &SessionStore) -> String {
    harness_architecture_id_from(store.entries())
}

fn harness_architecture_id_from(entries: &[JsValue]) -> String {
    if let Some(architecture) =
        last_setting_in(entries, "harnessArchitecture").filter(|value| !value.is_empty())
    {
        return architecture;
    }
    match last_setting_in(entries, "agentProfile").as_deref() {
        Some(profile @ ("standard" | "minimal" | "complex")) => profile.to_owned(),
        _ => "standard".to_owned(),
    }
}

/// 新的用户请求 = 新任务：上一条**已完成**的 run 清空，门禁重新武装（`runtime.ts:3917`）。
/// run 还活跃时不动它——没走完门禁链的任务跨回合续同一张图。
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

/// 回合开始时把最新架构图同步进治理状态机（`refreshHarness` / `runPrompt` 开头的重载）：
/// 档位或自定义架构切换、`PUT /harness` 保存后的角色工具覆盖 / 门禁序列都在下一回合生效；
/// run 活跃时 `set_harness` 自身拒绝替换，保持旧快照跑完当前任务。
fn refresh_governance_harness(governance: &mut Governance, store: &SessionStore, workspace: &Path) {
    if governance.active() {
        return;
    }
    let document =
        meow_store::harness_document::load_document(workspace, &harness_architecture_id(store));
    governance.workflow().set_harness(&document);
}

/// 会话历史：`message` 条目的 `message` 字段（不含本轮用户消息，循环自己追加）。
/// 一回合的系统消息（`runtime.ts:9969` 的 `systemMessages()`）：基线 → instructions →
/// 增量段（行为 + 环境）。顺序就是缓存语义，别调换。
///
/// 指令段（AGENTS.md / 规则 / 记忆 / 技能索引）由 `meow_prompt::instructions` 装配；
/// 在它接上之前这里只发基线与增量段——但**基线必须发**：没有 system 消息时模型拿不到
/// 任何工作方式约束，回答质量会明显低于 Node。
pub(crate) fn system_messages(
    store: &SessionStore,
    workspace: &Path,
    home: &Path,
    approval_mode: &str,
) -> Vec<Value> {
    let mut parts = system_parts(store.entries(), workspace, home, approval_mode);
    prepend_harness_prompt(&mut parts, store.entries(), workspace);
    parts.to_messages()
}

/// 架构图主 Agent 节点写了 `systemPrompt` 时：按 Node `systemSegments` 的语义放到增量段最前
/// （基线保持档位提示词不动）。只有主路径（enableTaskTool）才叠加，侧栏 / 子 Agent 不叠加。
pub(crate) fn prepend_harness_prompt(
    parts: &mut SystemParts,
    entries: &[JsValue],
    workspace: &Path,
) {
    let arch = harness_architecture_id_from(entries);
    let document = meow_store::harness_document::load_document(workspace, &arch);
    if let Some(prompt) = crate::routes_harness::root_agent_prompt(&document) {
        parts.segments.insert(0, prompt);
    }
}

/// 一回合 system 消息的三个组成部分（`/session/context` 的估算要用同一份）。
pub(crate) struct SystemParts {
    pub baseline: String,
    pub instructions: Option<String>,
    pub segments: Vec<String>,
    /// 技能索引正文（随 instructions 一起发；单独留出来做归因）
    pub skill_index: Option<String>,
    pub skill_count: usize,
}

impl SystemParts {
    pub(crate) fn to_messages(&self) -> Vec<Value> {
        let mut messages = vec![serde_json::json!({ "role": "system", "content": self.baseline })];
        if let Some(text) = self.instructions.as_deref() {
            messages.push(serde_json::json!({ "role": "system", "content": text }));
        }
        for segment in &self.segments {
            messages.push(serde_json::json!({ "role": "system", "content": segment }));
        }
        messages
    }
}

/// 装配 system 消息的三段。指令段与增量段都要读盘，回合与 `/session/context` 共用。
pub(crate) fn system_parts(
    entries: &[JsValue],
    workspace: &Path,
    home: &Path,
    approval_mode: &str,
) -> SystemParts {
    system_parts_with_settings(
        entries,
        workspace,
        home,
        approval_mode,
        &RuntimeSettings::shared(),
    )
}

/// 同 [`system_parts`]，但由调用方给运行态（单测注入，避免进程级单例串味）。
pub(crate) fn system_parts_with_settings(
    entries: &[JsValue],
    workspace: &Path,
    home: &Path,
    approval_mode: &str,
    settings: &RuntimeSettings,
) -> SystemParts {
    let profile_id =
        last_setting_in(entries, "agentProfile").unwrap_or_else(|| "standard".to_owned());
    let baseline = meow_agents::agent_profile_for(&profile_id)
        .profile()
        .map(|profile| profile.prompt.to_string())
        .unwrap_or_else(meow_agents::base_system_prompt);
    // 指令段（AGENTS.md / CLAUDE.md / 规则 / @引用 / 祖先 / 记忆 / 技能索引）：Node 把它放在
    // 基线之后、增量段之前（`runtime.ts:9988`），它是稳定段，缓存断点落在这里。
    // 内置技能根与 Node 同源（`builtinSkillsDir()`）：桌面端注入 `MEOWCODE_MARKETPLACE_DIR`。
    let builtin = meow_store::skills::builtin_skills_dir();
    let instructions =
        crate::settings_bridge::load_instructions(settings, workspace, home, builtin.as_deref());
    let instructions_text = instructions.text.clone().filter(|text| !text.is_empty());
    let platform = if cfg!(windows) { "win32" } else { "linux" };
    let facts = meow_prompt::EnvironmentFacts {
        workspace: workspace.to_string_lossy().to_string(),
        platform: Some(platform.to_owned()),
        approval_mode: Some(approval_mode.to_owned()),
        today: None,
        shell: None,
    };
    // `MEOWCODE_SHELL` / `$SHELL` 与 Node 同源（`buildEnvironmentSegment` 的入参）。
    let env = meow_prompt::ShellEnv {
        meowcode_shell: std::env::var("MEOWCODE_SHELL").ok(),
        shell: std::env::var("SHELL").ok(),
    };
    let segments = meow_prompt::build_agent_segments(&facts, platform, &env, &|path: &str| {
        Path::new(path).is_file()
    });
    SystemParts {
        baseline,
        instructions: instructions_text,
        segments,
        skill_index: instructions.skill_index.clone(),
        skill_count: instructions.skill_count,
    }
}

fn history_messages(store: &SessionStore) -> Vec<Value> {
    // 与 Node `session.effectiveMessages` 同口径：压缩摘要 / 保留段 / 全量 context_note 投影
    // （模式注记、语色、插件、@文件与子 Agent 完成注记）都在这里重建。
    meow_core::compaction_hook::effective_messages(store.entries())
}

/// 工具目录：`fixtures/tools/tool-definitions.json` 里 [`EXECUTABLE_TOOLS`] 的子集。
pub(crate) fn tool_catalog() -> Vec<Value> {
    tool_catalog_for(crate::provider_registry::active_provider().as_ref())
}

/// 按指定会话的 provider 装配工具目录：`web_search` 的可见性跟会话当前模型走
///（Node `computeTools` 里的 `this.webSearchSupported()` 是成 runtime 的）。
pub(crate) fn tool_catalog_for(provider: Option<&Value>) -> Vec<Value> {
    static CATALOG: OnceLock<Vec<Value>> = OnceLock::new();
    let mut catalog = CATALOG
        .get_or_init(|| {
            let definitions: Value =
                serde_json::from_str(include_str!("../../fixtures/tools/tool-definitions.json"))
                    .expect("fixtures/tools/tool-definitions.json is valid JSON");
            definitions
                .as_array()
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .filter(|definition| {
                    definition["function"]["name"]
                        .as_str()
                        .is_some_and(|name| EXECUTABLE_TOOLS.contains(&name))
                })
                .collect()
        })
        .clone();
    // 插件创作三件套是 Node 的动态工具（内置插件注册），不在这份静态 fixture 里。
    // 插件三件套由调用方按 Node 的顺序追加（admit / MCP 之后），见
    // `plugin_tool_definitions`。
    // `web_search` / `web_fetch` 只在当前 provider 真有能力时出现（Node 的
    // `webSearchSupported()` / `webToolsForTurn`）：注入后端的条件与这里同源，
    // 发出去却执行不了只会让模型撞一次 `Unknown tool`。
    // 记忆总开关关闭：`memory_*` 三条一起撤下（`runtime.ts:2157-2162`）。
    // 文件仍在磁盘，模型要读就用普通 `read_file`。
    if !RuntimeSettings::shared().memory_enabled() {
        catalog.retain(|definition| {
            let name = definition["function"]["name"].as_str().unwrap_or_default();
            !matches!(name, "memory_read" | "memory_write" | "memory_delete")
        });
    }
    let web = web_tool_definitions(
        !crate::web_tools::search_available_for(provider),
        !crate::web_tools::fetch_available(),
    );
    catalog.retain(|definition| {
        let name = definition["function"]["name"].as_str().unwrap_or_default();
        !web.contains(&name)
    });
    catalog
}

/// 当前 env 下不可用的 web 工具名。
fn web_tool_definitions(no_search: bool, no_fetch: bool) -> Vec<&'static str> {
    let mut skipped = Vec::new();
    if no_search {
        skipped.push("web_search");
    }
    if no_fetch {
        skipped.push("web_fetch");
    }
    skipped
}

// ---------------------------------------------------------------------------
// JS 语义小工具
// ---------------------------------------------------------------------------

/// `string.length`：UTF-16 码元。
fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// `number.toLocaleString()`：逗号分组的千分位（`1000001` → `1,000,001`）。
fn group_digits(digits: &str) -> String {
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, ch) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn digit_grouping_matches_to_locale_string() {
        assert_eq!(group_digits("1000001"), "1,000,001");
        assert_eq!(group_digits("1000000"), "1,000,000");
        assert_eq!(group_digits("999"), "999");
        assert_eq!(group_digits("7"), "7");
    }

    #[test]
    fn prompt_too_large_uses_the_real_token_estimator() {
        let small = serde_json::json!({
            "id": "tiny",
            "contextWindow": 4_000,
            "maxTokens": 1_000,
        });
        let attachments = parse_attachments(&serde_json::json!({})).unwrap();
        // 4 万字符的英文 ≈ 1 万 tokens，加上输出预留与安全余量必然放不进 4000
        let error =
            prompt_too_large(Some(&small), &"a".repeat(40_000), &attachments).expect("must reject");
        assert_eq!(error.context_window, 4_000.0);
        assert!(error.message().starts_with("当前消息/附件约 "));
        // 短文本放得下
        assert!(prompt_too_large(Some(&small), "hi", &attachments).is_none());
        // 没有窗口 / 窗口非法：不拦（Node 的 `!window || window <= 0`）
        assert!(prompt_too_large(None, &"a".repeat(40_000), &attachments).is_none());
        let no_window = serde_json::json!({ "id": "x", "contextWindow": 0 });
        assert!(prompt_too_large(Some(&no_window), &"a".repeat(40_000), &attachments).is_none());
    }

    #[test]
    fn attachments_follow_the_node_error_messages() {
        let error = parse_attachments(&serde_json::json!({"images": "x"})).unwrap_err();
        assert_eq!(error, "images must be an array");
        let error = parse_attachments(
            &serde_json::json!({"images": [{"mimeType": "image/bmp", "data": "a"}]}),
        )
        .unwrap_err();
        assert_eq!(error, "unsupported image type: image/bmp");
        let error = parse_attachments(&serde_json::json!({"images": [{"mimeType": "image/png"}]}))
            .unwrap_err();
        assert_eq!(error, "image data must be a base64 string");
        let error = parse_attachments(
            &serde_json::json!({"documents": [{"mimeType": "text/plain", "data": "a"}]}),
        )
        .unwrap_err();
        assert_eq!(error, "unsupported document type: text/plain (PDF only)");
        assert!(
            parse_attachments(&serde_json::json!({}))
                .unwrap()
                .is_empty()
        );
        assert!(
            !parse_attachments(&serde_json::json!({
                "images": [{"mimeType": "IMAGE/PNG", "data": "aGk="}]
            }))
            .unwrap()
            .is_empty()
        );
    }

    #[test]
    fn pdf_documents_are_kept_with_name_and_page_count() {
        let pdf = base64::Engine::encode(
            &base64::engine::general_purpose::STANDARD,
            crate::pdf_engine::sample_pdf(&["page one", "page two"]),
        );
        let parsed = parse_attachments(&serde_json::json!({
            "documents": [
                {"mimeType": "APPLICATION/PDF", "data": pdf, "name": "  report.pdf  "},
                {"mimeType": "application/pdf", "data": "bm90IGEgcGRm"}
            ]
        }))
        .unwrap();
        assert_eq!(parsed.documents.len(), 2);
        let first = &parsed.documents[0];
        assert_eq!(first["mimeType"], "application/pdf");
        assert_eq!(first["name"], "report.pdf");
        assert_eq!(first["pages"], 2);
        let second = &parsed.documents[1];
        assert_eq!(second["name"], "document.pdf");
        assert!(second.get("pages").is_none());
    }

    #[test]
    fn system_messages_put_the_baseline_first_then_the_segments() {
        let (dir, mut store) = session_with_settings("system-messages", &[]);
        std::fs::write(dir.join("AGENTS.md"), "WORKSPACE RULE MARKER").unwrap();
        let messages = system_messages(&store, &dir, &dir, "auto");
        // 基线 → 指令段 → 增量段（行为 + 环境）
        assert_eq!(messages.len(), 4, "{messages:?}");
        // 基线 = 档位提示词（没有设置时 standard 档）
        assert_eq!(
            messages[0]["content"].as_str().unwrap(),
            meow_agents::base_system_prompt()
        );
        // 指令段：AGENTS.md 走 `<!-- source: -->` 标记，记忆段（这里只有准则）跟在后面
        let instructions = messages[1]["content"].as_str().unwrap();
        assert!(
            instructions.starts_with(meow_prompt::instructions::INSTRUCTIONS_PREFIX),
            "{instructions}"
        );
        assert!(
            instructions.contains(
                "<!-- source: AGENTS.md -->
WORKSPACE RULE MARKER"
            ),
            "{instructions}"
        );
        assert!(instructions.contains("## Memory"), "{instructions}");
        assert!(instructions.contains("memory_write"), "{instructions}");
        assert!(
            messages[2]["content"]
                .as_str()
                .unwrap()
                .contains("Working rules beyond the baseline:")
        );
        let environment = messages[3]["content"].as_str().unwrap();
        assert!(
            environment.starts_with("Environment: workspace "),
            "{environment}"
        );
        assert!(environment.contains("approval auto"), "{environment}");
        let _ = store.close();
        let _ = std::fs::remove_dir_all(dir);

        // 会话里的档位设置会影响基线
        let (dir, mut store) = session_with_settings(
            "system-messages-minimal",
            &[serde_json::json!({"agentProfile": "minimal"})],
        );
        let minimal = system_messages(&store, &dir, &dir, "auto");
        assert_eq!(
            minimal[0]["content"].as_str().unwrap(),
            meow_agents::minimal_system_prompt()
        );
        let _ = store.close();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn context_notes_are_projected_into_history() {
        let (dir, mut store) = session_with_settings("background-note", &[]);
        store
            .append_context_note("Background subagent done", "subagent")
            .expect("append subagent note");
        store
            .append_context_note("style note", "style")
            .expect("append style note");
        store
            .append_context_note("mode note", "plan")
            .expect("append mode note");
        let messages = history_messages(&store);
        assert_eq!(messages.len(), 3, "{messages:?}");
        assert_eq!(messages[0]["role"], "user");
        assert_eq!(messages[0]["content"], "Background subagent done");
        assert_eq!(messages[1]["content"], "style note");
        assert_eq!(messages[2]["content"], "mode note");
        let _ = store.close();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn tool_catalog_only_contains_tools_with_executors() {
        let catalog = tool_catalog();
        // web 工具只在当前 env 的 provider 真有能力时出现，其余静态工具恒在。
        let skipped = web_tool_definitions(
            !crate::web_tools::search_available(),
            !crate::web_tools::fetch_available(),
        );
        // 插件三件套由 `plugin_tool_definitions()` 在装配层追加，不在 `tool_catalog()` 里
        assert_eq!(
            catalog.len(),
            EXECUTABLE_TOOLS.len() - skipped.len() - plugin_tool_definitions().len()
        );
        for definition in &catalog {
            let name = definition["function"]["name"].as_str().unwrap();
            assert!(EXECUTABLE_TOOLS.contains(&name), "{name}");
            assert!(!skipped.contains(&name), "{name} must not be advertised");
        }
    }

    /// 建一个带若干 `session_settings` 条目的会话（每个对象一条，按传入顺序追加）。
    fn session_with_settings(
        name: &str,
        settings: &[serde_json::Value],
    ) -> (PathBuf, SessionStore) {
        let dir = std::env::temp_dir().join(format!(
            "meow-prompt-settings-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let path = dir.join("session.jsonl");
        let mut session =
            HostSession::create(&path, dir.to_str().expect("temp dir is UTF-8")).expect("session");
        for entry in settings {
            let entry = JsValue::parse(&entry.to_string()).expect("settings json");
            session
                .store_mut()
                .append_session_settings(&entry)
                .expect("append session settings");
        }
        session.close().expect("close session");
        let store = SessionStore::load(&path).expect("reload session");
        (dir, store)
    }

    #[test]
    fn session_settings_are_read_from_the_last_entry_that_carries_the_key() {
        let (dir, store) = session_with_settings(
            "settings",
            &[
                serde_json::json!({ "approvalMode": "auto", "mode": "goal", "agentProfile": "minimal" }),
                serde_json::json!({ "mode": "default", "harnessArchitecture": "custom-graph" }),
                serde_json::json!({ "harnessArchitecture": "" }),
            ],
        );
        // 空串是显式的「跟随档位」，要盖掉更早的自定义架构选择
        assert_eq!(chat_mode(&store), "default");
        assert_eq!(harness_architecture_id(&store), "minimal");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn session_settings_fall_back_to_the_node_defaults() {
        let (dir, store) = session_with_settings(
            "defaults",
            &[
                serde_json::json!({ "mode": "bogus", "agentProfile": "bogus", "approvalMode": "auto" }),
            ],
        );
        assert_eq!(chat_mode(&store), "default");
        assert_eq!(harness_architecture_id(&store), "standard");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_removed_conversation_model_reports_the_stored_choice() {
        let (dir, store) = session_with_settings(
            "removed-provider",
            &[serde_json::json!({
                "providerId": "provider-gone",
                "model": "zcode/GLM-5.3-Flash"
            })],
        );
        let reason = conversation_provider_error(&store);
        assert!(reason.contains("provider-gone"), "{reason}");
        assert!(reason.contains("zcode/GLM-5.3-Flash"), "{reason}");
        assert!(reason.contains("no longer configured"), "{reason}");
        let _ = std::fs::remove_dir_all(&dir);

        let (dir, store) = session_with_settings("no-provider", &[]);
        assert!(
            conversation_provider_error(&store).contains("No configured model provider"),
            "new sessions keep the generic message"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_rejected_turn_persists_the_user_message_and_emits_a_terminal_error() {
        let dir = std::env::temp_dir().join(format!("meow-reject-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("ws")).expect("create workspace");
        let path = dir.join("session.jsonl");
        let workspace = dir.join("ws");
        let mut session =
            HostSession::create(&path, workspace.to_str().expect("workspace is UTF-8"))
                .expect("create session");
        let events = Arc::new(EventHub::new());
        reject_turn(
            &mut session,
            &events,
            "hello",
            None,
            &[],
            &[],
            None,
            "No configured model provider.",
            false,
        );
        session.close().expect("close session");

        let text = std::fs::read_to_string(&path).expect("read session");
        assert!(
            text.lines().any(|line| {
                let entry: Value = serde_json::from_str(line).expect("session line");
                entry["type"] == "turn_end" && entry["status"] == "error"
            }),
            "a failed turn must have a terminal turn_end"
        );
        assert!(
            text.contains("\"content\":\"hello\""),
            "user message is kept"
        );

        let frames: Vec<String> = events
            .subscribe()
            .replay
            .iter()
            .map(|frame| frame.frame.to_string())
            .collect();
        assert!(
            frames
                .iter()
                .any(|frame| frame.contains("\"type\":\"error\""))
        );
        assert!(
            frames
                .iter()
                .any(|frame| frame.contains("\"type\":\"turn_complete\""))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_completed_run_rearms_the_gate_but_an_active_run_carries_over() {
        let mut governance = Governance::new(GovernanceMode::Goal, "goal");
        assert!(governance.needs_admission(), "fresh runtime is gated");
        // T0：架构图上没有门禁，声明即完成
        governance
            .admit(&serde_json::json!({ "tier": "T0", "task_shape": "trivial" }))
            .is_ok()
            .then_some(())
            .expect("T0 admission succeeds");
        assert!(
            !governance.needs_admission(),
            "admitted run unlocked the gate"
        );
        rearm_completed_run(&mut governance);
        assert!(
            governance.needs_admission(),
            "a completed run is cleared for the next task"
        );

        // T1：单 lane、门禁未走完 → run 活跃，下一条用户请求不清空
        governance
            .admit(&serde_json::json!({ "tier": "T1", "task_shape": "audit the widget" }))
            .is_ok()
            .then_some(())
            .expect("T1 admission succeeds");
        rearm_completed_run(&mut governance);
        assert!(
            !governance.needs_admission(),
            "an active run keeps the gate unlocked"
        );
        assert!(governance.gate_reason("write_file").is_none());
    }

    fn ids(queue: &SessionQueue) -> Vec<String> {
        queue.snapshots().into_iter().map(|item| item.id).collect()
    }

    fn queued(queue: &SessionQueue, id: &str) {
        queue.push(
            Some(id.to_owned()),
            format!("text of {id}"),
            Vec::new(),
            Vec::new(),
        );
    }

    #[test]
    fn queue_items_follow_the_node_reorder_semantics() {
        let queue = SessionQueue::new();
        queued(&queue, "a");
        queued(&queue, "b");
        queued(&queue, "c");
        assert_eq!(ids(&queue), ["a", "b", "c"]);

        // 移到锚点之前
        assert!(queue.reorder("c", Some("a")));
        assert_eq!(ids(&queue), ["c", "a", "b"]);
        // 锚点在原位置之后：按「移走之后」的锚点下标插入（`runtime.ts:3599-3601`）
        assert!(queue.reorder("c", Some("b")));
        assert_eq!(ids(&queue), ["a", "c", "b"]);
        // `beforeId = null` 是队尾
        assert!(queue.reorder("a", None));
        assert_eq!(ids(&queue), ["c", "b", "a"]);
        // 自己是自己的锚点：原样
        assert!(queue.reorder("b", Some("b")));
        assert_eq!(ids(&queue), ["c", "b", "a"]);
        // 不在队列里的 id / 锚点：`false` 且队列不变
        assert!(!queue.reorder("missing", None));
        assert!(!queue.reorder("a", Some("missing")));
        assert_eq!(ids(&queue), ["c", "b", "a"]);
    }

    #[test]
    fn steer_moves_the_item_to_the_front_and_keeps_the_queue() {
        let queue = SessionQueue::new();
        queued(&queue, "a");
        queued(&queue, "b");
        assert_eq!(
            queue.steer("b", || {}),
            Err("No active turn to steer.".to_owned())
        );
        queue.begin_turn(None);
        assert_eq!(
            queue.steer("missing", || {}),
            Err("Queued prompt not found.".to_owned())
        );
        let mut aborted = false;
        assert!(queue.steer("b", || aborted = true).is_ok());
        assert!(aborted);
        assert_eq!(ids(&queue), ["b", "a"]);
        queue.finish_turn("aborted");
        assert_eq!(ids(&queue), ["b", "a"]);
        assert_eq!(queue.take_front().map(|item| item.id), Some("b".to_owned()));
        queue.finish_turn("completed");
        assert_eq!(ids(&queue), ["a"]);
        // 普通停止没有插话标记，仍会清空队列。
        queue.begin_turn(None);
        queue.finish_turn("aborted");
        assert!(ids(&queue).is_empty());
    }

    #[test]
    fn queue_edits_are_spooled_for_the_session_writer() {
        let queue = SessionQueue::new();
        // 没给 id 时按 Node 的 `queueId ?? randomUUID()` 生成，且互不相同
        let first = queue.push(None, "one".to_owned(), Vec::new(), Vec::new());
        let second = queue.push(None, "two".to_owned(), Vec::new(), Vec::new());
        assert!(!first.is_empty() && first != second);
        let before = queue.spool.pending().len();

        // 编辑：原位替换，正文进代写槽（会话日志按 queueId 再追加一条）
        assert!(queue.edit(&first, "one (edited)"));
        assert_eq!(
            queue.snapshots()[0].text,
            "one (edited)",
            "position in the queue is kept"
        );
        assert_eq!(
            queue.spool.pending()[before..],
            [SpooledWrite::QueuedPrompt {
                queue_id: first.clone(),
                text: "one (edited)".to_owned()
            }]
        );

        // 移除：离开队列，代写一条 `queued_prompt_removed`（reason: "user"）
        assert!(queue.remove(&second));
        assert_eq!(ids(&queue), [first.as_str()]);
        assert_eq!(
            queue.spool.pending().last(),
            Some(&SpooledWrite::QueuedPromptRemoved {
                queue_id: second.clone(),
                reason: "user".to_owned()
            })
        );
        // 不在队列里：`false`，不产生代写
        let pending = queue.spool.pending().len();
        assert!(!queue.remove(&second));
        assert!(!queue.edit("missing", "x"));
        assert_eq!(queue.spool.pending().len(), pending);
    }

    #[test]
    fn a_queued_prompt_is_taken_exactly_once_when_its_turn_comes_up() {
        let queue = SessionQueue::new();
        queued(&queue, "a");
        queue.track();
        queue.track();
        assert_eq!(queue.in_flight(), 2, "two delivered turns are in flight");
        let item = queue.take("a").expect("queued item");
        assert_eq!(item.text, "text of a");
        assert!(queue.take("a").is_none(), "already taken");
        assert!(queue.take("removed-while-queued").is_none());
        queue.untrack();
        assert_eq!(queue.in_flight(), 1);
    }

    #[test]
    fn system_parts_reads_live_memory_and_instruction_switches() {
        let root =
            std::env::temp_dir().join(format!("meow-prompt-settings-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let ws = root.join("ws");
        let home = root.join("home");
        std::fs::create_dir_all(&ws).expect("ws");
        std::fs::create_dir_all(home.join(".meowcode").join("memory")).expect("memory");
        std::fs::write(ws.join("AGENTS.md"), "system-parts-agents-marker").expect("agents");
        std::fs::write(
            home.join(".meowcode").join("memory").join("MEMORY.md"),
            "- [note](note.md) — system-parts-memory-marker",
        )
        .expect("memory index");

        let all = RuntimeSettings::from_lookup(|_| None);
        let parts = system_parts_with_settings(&[], &ws, &home, "auto", &all);
        let text = parts.instructions.unwrap_or_default();
        assert!(text.contains("system-parts-agents-marker"), "{text}");
        assert!(text.contains("system-parts-memory-marker"), "{text}");

        let off = RuntimeSettings::from_lookup(|key| match key {
            "MEOWCODE_MEMORY" => Some("0".to_owned()),
            _ => None,
        });
        let parts = system_parts_with_settings(&[], &ws, &home, "auto", &off);
        let text = parts.instructions.unwrap_or_default();
        assert!(text.contains("system-parts-agents-marker"), "{text}");
        assert!(!text.contains("## Memory"), "{text}");
        assert!(!text.contains("system-parts-memory-marker"), "{text}");
        std::fs::remove_dir_all(&root).ok();
    }
}
