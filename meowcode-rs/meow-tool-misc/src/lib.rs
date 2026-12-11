//! MeowCode 工具执行器（meow-tool-misc）。
//!
//! 「其余内置工具」这一批：Node 侧的唯一事实来源是 `src/agent/tools.ts` 的 `executeTool`
//! 分支、`src/agent/git-tools.ts`、`src/agent/session-search.ts`、`src/agent/web-search.ts`、
//! `src/agent/web-fetch.ts` 与 `src/agent/tool-input.ts` / `tool-feedback.ts` /
//! `ask-questions.ts`。
//!
//! # 模块
//!
//! - [`git`]：`git` 工具的 action 分发、输出整形与错误文案（git 服务走 `meow-git`）。
//! - [`memory`]：`memory_read` / `memory_write` / `memory_delete`（落盘与索引走 `meow-store`）。
//! - [`session_search`]：`session_search` 的入参校验、预算封顶与命中格式化
//!   （检索走 `meow-store::SessionCatalog`）。
//! - [`web`]：`web_search` / `web_fetch` 的后端选择、响应解析、结果格式化、URL 与私网守卫；
//!   **搜索/抓取本身由调用方注入**，请求头复用 `meow-providers::net`。
//! - [`misc`]：`update_plan` / `context_status` / `diagnostics` / `ask_user` / `task`
//!   的纯逻辑部分（入参校验与文案；副作用留给调用方）。
//! - [`output`]：`degradeStructuredOutput`（超预算落盘 + 可续读指针）。
//! - [`result`]：`ToolResult` 与它的键序（`{ ok, output }` vs `{ output, ok }`）。
//! - [`jsutil`]：`String(x)` / `Number(x)` / UTF-16 切片这些 JS 语义。
//!
//! # 契约
//!
//! `node scripts/rust-tool-misc-contract.mjs record` 用 Node 的 `executeTool` 在临时工作区 /
//! 临时 git 仓库上跑矩阵，录下 `ToolResult` 与请求之后的文件树到
//! `meowcode-rs/fixtures/tool-misc/`；`tests/contract.rs` 按同一份 `cases.json` 物化同样的
//! 目录、跑同一个工具，逐字节比对，失败时报首个差异位置与上下文。
//!
//! # 已知偏差
//!
//! - `session_search`：`meow-store` 刻意只读，不把重建的影子索引写回 `sessions/.search/*.json`
//!   （桌面端里 Node 与 Rust 两个进程并存，同一份缓存不该有两个写入方）。
//! - `commit_context`：Node 的 `collectCommitContext` 还会取一份 `patchText` 给提交信息生成用，
//!   本工具不消费，刻意不跑那次 `git diff --cached`。
//! - `task` 入参的 JSON 解析报错文案是 V8 引擎私有的（serde_json 措辞不同），
//!   契约比对时两边都归一化成 `<json-error>`。

pub mod git;
pub mod jsutil;
pub mod memory;
pub mod misc;
pub mod output;
pub mod result;
pub mod session_search;
pub mod web;

pub use output::{Degraded, STRUCTURED_OUTPUT_TOKENS, degrade_structured_output};
pub use result::{KeyOrder, ToolResult};

use std::path::Path;

use serde_json::Value;

/// 一次工具调用的环境：工作区、user 层记忆的 home、以及三处注入点。
///
/// 注入是刻意的：`web_search` / `web_fetch` 的网络层、`session_search` 的会话目录、
/// `diagnostics` 的 LSP 扫描都不属于本批工具的「纯逻辑」，由调用方给。
pub struct ToolContext<'a> {
    pub workspace: &'a Path,
    /// user 层记忆目录的父目录（Node 的 `os.homedir()`）
    pub home_dir: &'a Path,
    pub allow_outside_workspace: bool,
    pub web_search: Option<web::WebSearchFn<'a>>,
    pub web_fetch: Option<web::WebFetchFn<'a>>,
    pub session_search: Option<session_search::SessionSearchOptions>,
    pub diagnostics: Option<&'a dyn Fn(&misc::DiagnosticsRequest) -> ToolResult>,
    /// `context_status` 的用量锚点（executeTool 拿不到 runtime 的用量）
    pub context_usage: Option<misc::ContextUsage>,
    pub context_state: misc::ContextStatusState,
    /// `ask_user` 的答案（按题序对齐）
    pub ask_answers: Vec<String>,
}

impl<'a> ToolContext<'a> {
    pub fn new(workspace: &'a Path, home_dir: &'a Path) -> Self {
        Self {
            workspace,
            home_dir,
            allow_outside_workspace: false,
            web_search: None,
            web_fetch: None,
            session_search: None,
            diagnostics: None,
            context_usage: None,
            context_state: misc::ContextStatusState::default(),
            ask_answers: Vec::new(),
        }
    }
}

/// 本批工具的 `executeTool` 分发：返回 `None` 表示「不在本批范围」
/// （调用方应继续走别的执行器，而不是把它当成 `Unknown tool`）。
pub fn execute_tool(name: &str, input: &Value, ctx: &ToolContext<'_>) -> Option<ToolResult> {
    match name {
        "git" => Some(git::execute_git_tool(input, ctx.workspace)),
        "memory_read" => Some(memory::memory_read(input, ctx.workspace, ctx.home_dir)),
        "memory_write" => Some(memory::memory_write(input, ctx.workspace, ctx.home_dir)),
        "memory_delete" => Some(memory::memory_delete(input, ctx.workspace, ctx.home_dir)),
        "session_search" => Some(session_search::run_session_search_tool(
            input,
            &ctx.workspace.to_string_lossy(),
            ctx.session_search.as_ref(),
        )),
        "web_search" => Some(web::web_search_tool(input, ctx.workspace, ctx.web_search)),
        "web_fetch" => Some(web::web_fetch_tool(input, ctx.workspace, ctx.web_fetch)),
        "update_plan" => Some(misc::update_plan()),
        "diagnostics" => ctx
            .diagnostics
            .map(|runner| misc::diagnostics_tool(input, ctx.allow_outside_workspace, runner)),
        "context_status" => Some(context_status_tool(input, ctx)),
        "ask_user" => {
            let (_, output) = misc::ask_user_tool(input, &ctx.ask_answers);
            Some(ToolResult::output_first(output, true))
        }
        _ => None,
    }
}

/// `context_status`：入参门禁不通过时回拒绝文案，否则按用量锚点作答。
fn context_status_tool(input: &Value, ctx: &ToolContext<'_>) -> ToolResult {
    let raw = serde_json::to_string(input).unwrap_or_default();
    match misc::validate_context_status_input(Some(&raw)) {
        Err(error) => ToolResult::ok_first(
            misc::format_tool_rejection(
                "context_status",
                misc::RejectionKind::InvalidArguments,
                &error,
                Some(&raw),
                None,
                None,
            ),
            false,
        ),
        Ok(validated) => {
            let usage = ctx.context_usage.clone().unwrap_or_default();
            ToolResult::ok_first(
                misc::context_status_output_for(&validated, &usage, ctx.context_state),
                true,
            )
        }
    }
}
