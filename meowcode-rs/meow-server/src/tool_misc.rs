//! 「其余内置工具」的宿主装配：把 [`meow_tool_misc::execute_tool`] 接到回合的工具执行面上。
//!
//! Node 侧这些工具散在 `src/agent/tools.ts` 的 `executeTool` 里（`git` / `memory_*` /
//! `session_search` / `update_plan` / `diagnostics` / `web_*`），`context_status` / `ask_user`
//! 是 runtime 的虚拟工具（`runtime.ts:8878`、`:8907`）。`meow-tool-misc` 已经逐条对齐了它们的
//! 入参校验与文案，这一层只补宿主才知道的东西：
//!
//! - **工作区与 `homeDir`**：`git` 的仓库根、`memory_*` 的 user 层落点
//!   （`memory.ts:56` 的 `homeDir ?? os.homedir()`）；
//! - **`session_search` 的会话目录**：宿主没有 `MEOWCODE_SESSIONS_DIR`，先按
//!   「工作区父目录下的 `sessions/`」推断（契约脚本与演练根都是 `root/workspace` +
//!   `root/sessions`）；推断不出来就不接，让它落到 `Unknown tool`。生产路径（桌面端是
//!   `%APPDATA%\MeowCode\agent\sessions`）要由调用方用 [`MiscTools::with_session_search`] 显式给。
//!
//! # 刻意不接
//!
//! - **`ask_user`**：Node 在 runtime 里 emit 问题卡片、挂起回合等 `/answer`（`runtime.ts:8878`）。
//!   宿主没有这条交互链路，硬接只会回一句「（未回答）」——把「没问过用户」伪装成「用户没回答」，
//!   所以交给 [`HostToolRunner`](crate::turn_host::HostToolRunner) 的兜底分支回 `Unknown tool`。
//! - **`diagnostics`**：LSP 扫描器由 [`MiscTools::with_diagnostics`] 注入（生产用
//!   [`lsp_diagnostics_backend`]：`meow-lsp` 的 async 扫描投递到专用线程，见下）；没注入时
//!   仍交给兜底分支。工具语义（`path` / `maxResults` / 文案）在 `meow-tool-misc::misc`。
//! - **`web_search` / `web_fetch`**：要 provider-native 搜索 / 抓取后端与守卫。没有注入时工具
//!   会回「not available for the current model」——那是把宿主的缺口说成模型能力，比
//!   `Unknown tool` 更难排查，所以同样不接。
//!
//! # `context_status` 的用量锚点
//!
//! 真实用量来自 runtime 的 `getContextUsage()`，runner 拿不到。这里按「回合正在跑」作答：
//! `has_active_turn = true`，`compacting` / `has_uncompacted_messages` 未知按 false 走，
//! 于是 `action=compact` 回「Nothing to compact yet.」（不会谎称已经排上压缩）。等回合循环
//! 把用量与压缩状态暴露出来，用 [`MiscTools::with_context_usage`] /
//! [`MiscTools::with_context_state`] 覆盖即可。

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, mpsc as std_mpsc};

use meow_core::tools::{ToolCallInput, ToolOutcome};
use meow_tool_misc::ToolContext;
use meow_tool_misc::misc::{ContextStatusState, ContextUsage, DiagnosticsRequest};
use meow_tool_misc::session_search::SessionSearchOptions;
use serde_json::Value;

/// 「其余内置工具」的执行器：工作区 + user 层记忆的 home + 越界开关。
///
/// `execute` 返回 `None` = 本次调用不归这一批（未知工具、`ask_user`、未注入后端的
/// `diagnostics` / `web_*`、未接 `tool_search`、以及推断不出会话目录的 `session_search`），
/// 调用方继续走别的执行器。`tool_search` 的两种接法见 [`MiscTools::with_tool_search`]。
/// `web_search` 的后端：进程级共享（Node 的 `webToolsForTurn` 每回合注入同一份配置）。
pub type SearchBackend =
    Arc<dyn Fn(&str) -> Result<meow_tool_misc::web::WebSearchResult, String> + Send + Sync>;
/// `web_fetch` 的后端。
pub type FetchBackend =
    Arc<dyn Fn(&str) -> Result<meow_tool_misc::web::WebFetchOutcome, String> + Send + Sync>;
/// `diagnostics` 的 LSP 扫描器（`ToolContext.diagnostics` 注入点）。
pub type DiagnosticsBackend =
    Arc<dyn Fn(&DiagnosticsRequest) -> meow_tool_misc::ToolResult + Send + Sync>;

#[derive(Clone)]
pub struct MiscTools {
    workspace: PathBuf,
    home_dir: PathBuf,
    allow_outside_workspace: bool,
    /// 显式指定的会话目录（`MEOWCODE_SESSIONS_DIR`）；`None` = 按工作区布局推断
    sessions_dir: Option<PathBuf>,
    /// `session_search` 要排除的当前会话（Node 的 `sessionSearchScope`）
    exclude_session_id: Option<String>,
    /// `context_status` 的用量锚点；`None` = 默认（0 tokens、窗口未知）
    context_usage: Option<ContextUsage>,
    /// 回合循环每轮更新的实时用量（优先于上面的固定值）
    context_usage_source: Option<Arc<dyn Fn() -> Option<ContextUsage> + Send + Sync>>,
    /// `context_status action=compact`：工具置位，回合线程在工具批次后消费。
    context_compaction: Option<Arc<std::sync::atomic::AtomicBool>>,
    /// `context_status action=compact` 要看的回合状态
    context_state: ContextStatusState,
    /// `web_search` 的后端（`crate::web_tools::search_fn`）；`None` = 这个模型没有搜索能力
    web_search: Option<SearchBackend>,
    /// `web_fetch` 的后端（`crate::web_tools::fetch_fn`）
    web_fetch: Option<FetchBackend>,
    /// `diagnostics` 的 LSP 扫描器；`None` = 本批不接（落到兜底 `Unknown tool`）
    diagnostics: Option<DiagnosticsBackend>,
    /// `tool_search` 的去处：`None` = 不接（MCP 层自己分派）；`Some(Mcp)` = 转给 MCP
    /// 注册表（含 deferred 提升）；`Some(Empty)` = 没有动态工具表，按空注册表作答。
    tool_search: Option<ToolSearchRoute>,
}

/// `tool_search` 的两条路（见 [`MiscTools::with_tool_search`]）。
#[derive(Clone)]
pub enum ToolSearchRoute {
    /// 生产路径：动态工具在 MCP 注册表里，命中后还能把 deferred 工具提升回可见区。
    Mcp(Arc<crate::mcp_tools::McpTools>),
    /// 没有 MCP 宿主（或一个 server 都没配）：Node 的空注册表文案。
    Empty,
}

impl std::fmt::Debug for MiscTools {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("MiscTools")
            .field("workspace", &self.workspace)
            .field("home_dir", &self.home_dir)
            .field("allow_outside_workspace", &self.allow_outside_workspace)
            .field("sessions_dir", &self.sessions_dir)
            .field("exclude_session_id", &self.exclude_session_id)
            .field("context_usage", &self.context_usage)
            .field("context_state", &self.context_state)
            .field("web_search", &self.web_search.is_some())
            .field("web_fetch", &self.web_fetch.is_some())
            .field("diagnostics", &self.diagnostics.is_some())
            .field("tool_search", &self.tool_search.is_some())
            .finish()
    }
}

impl MiscTools {
    pub fn new(
        workspace: impl Into<PathBuf>,
        home_dir: impl Into<PathBuf>,
        allow_outside_workspace: bool,
    ) -> Self {
        Self {
            workspace: workspace.into(),
            home_dir: home_dir.into(),
            allow_outside_workspace,
            sessions_dir: None,
            exclude_session_id: None,
            context_usage: None,
            context_usage_source: None,
            context_compaction: None,
            // `execute` 只会在回合里被调用（runner 由 `run_turn` 持有），所以「有活动回合」是
            // 确定信息；回合内至少有当前用户消息，`action=compact` 可以安排压缩。
            context_state: ContextStatusState {
                has_active_turn: true,
                has_uncompacted_messages: true,
                ..Default::default()
            },
            web_search: None,
            web_fetch: None,
            diagnostics: None,
            tool_search: None,
        }
    }

    /// 接上网络层：`web_search` / `web_fetch` 的后端由 [`crate::web_tools`] 提供，
    /// 没接时这两个工具回 `Unknown tool`（而不是把宿主缺口说成模型能力）。
    pub fn with_web(mut self, search: Option<SearchBackend>, fetch: Option<FetchBackend>) -> Self {
        self.web_search = search;
        self.web_fetch = fetch;
        self
    }

    /// 接上 LSP 扫描器（`meow-tool-misc::misc::diagnostics_tool` 的注入点）。
    pub fn with_diagnostics(mut self, backend: DiagnosticsBackend) -> Self {
        self.diagnostics = Some(backend);
        self
    }

    /// 生产用：把 [`lsp_diagnostics_backend`] 绑到当前工作区。
    pub fn with_lsp_diagnostics(mut self) -> Self {
        self.diagnostics = Some(lsp_diagnostics_backend(&self.workspace));
        self
    }

    /// 接上 `tool_search`：`Some(mcp)` 走 MCP 注册表（deferred 提升也在那里），
    /// `None` 按空注册表作答（Node 在没有动态工具时也是这个文案，不是 `Unknown tool`）。
    pub fn with_tool_search(mut self, mcp: Option<Arc<crate::mcp_tools::McpTools>>) -> Self {
        self.tool_search = Some(match mcp {
            Some(mcp) => ToolSearchRoute::Mcp(mcp),
            None => ToolSearchRoute::Empty,
        });
        self
    }

    /// 显式给会话目录与要排除的会话（`runtime.ts:6177` 的 `sessionSearchScope`）。
    ///
    /// HTTP 回合在 `run_job` 里同时拿着 `state.inner.catalog.sessions_dir()` 与 `session_id`，
    /// 生产路径应该走这里，而不是靠工作区布局推断。
    pub fn with_session_search(
        mut self,
        sessions_dir: impl Into<PathBuf>,
        exclude_session_id: Option<String>,
    ) -> Self {
        self.sessions_dir = Some(sessions_dir.into());
        self.exclude_session_id = exclude_session_id;
        self
    }

    /// 注入 `getContextUsage()` 的等价物（回合循环暴露用量后由宿主调用）。
    pub fn with_context_usage(mut self, usage: ContextUsage) -> Self {
        self.context_usage = Some(usage);
        self
    }

    /// 实时用量来源：每轮请求前由回合循环写进共享单元，`context_status` 调用时读取。
    pub fn with_context_usage_source(
        mut self,
        source: Arc<dyn Fn() -> Option<ContextUsage> + Send + Sync>,
    ) -> Self {
        self.context_usage_source = Some(source);
        self
    }

    /// `context_status action=compact` 的请求位：工具置位，回合线程在工具批次后消费。
    pub fn with_context_compaction_request(
        mut self,
        flag: Arc<std::sync::atomic::AtomicBool>,
    ) -> Self {
        self.context_compaction = Some(flag);
        self
    }

    /// 注入 `action=compact` 要看的回合状态（`compacting` / 未压缩消息计数）。
    pub fn with_context_state(mut self, state: ContextStatusState) -> Self {
        self.context_state = state;
        self
    }

    /// 执行一次本批工具调用；`None` = 不在本批范围。
    pub fn execute(&self, call: &ToolCallInput) -> Option<ToolOutcome> {
        // Node 的 `validateToolInput` 在 runtime 层做，宿主这一层沿用 `tool_exec` 的口径：
        // 非法 JSON / 非对象都当空入参，由各工具自己回默认值或门禁文案。
        let input = match serde_json::from_str::<Value>(&call.arguments) {
            Ok(Value::Object(map)) => Value::Object(map),
            _ => Value::Object(serde_json::Map::new()),
        };
        if call.name == "context_status"
            && input.get("action").and_then(Value::as_str) == Some("compact")
            && self.context_state.has_active_turn
            && !self.context_state.compacting
            && self.context_state.has_uncompacted_messages
        {
            if let Some(flag) = &self.context_compaction {
                flag.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }
        if call.name == "tool_search" {
            return Some(match self.tool_search.as_ref()? {
                ToolSearchRoute::Mcp(mcp) => mcp.execute(call, &self.workspace),
                ToolSearchRoute::Empty => {
                    let mut registry = meow_tool_shared::DynamicToolRegistry::new();
                    let result = meow_tool_shared::search_dynamic_tools(&mut registry, &input);
                    ToolOutcome::text(result.output(), result.ok())
                }
            });
        }
        let session_search = match call.name.as_str() {
            // 没有会话目录就没有可检索的东西：交给别的执行器（最终 `Unknown tool`），
            // 而不是让工具回「not available in this runtime」——那是别的宿主的结论。
            "session_search" => Some(self.session_search_options()?),
            "ask_user" => return None,
            // 没有注入后端时交给别的执行器；注入了就按 Node 的工具语义执行。
            "web_search" if self.web_search.is_none() => return None,
            "web_fetch" if self.web_fetch.is_none() => return None,
            _ => None,
        };
        let mut ctx = ToolContext::new(&self.workspace, &self.home_dir);
        ctx.allow_outside_workspace = self.allow_outside_workspace;
        ctx.session_search = session_search;
        ctx.web_search = self.web_search.as_ref().map(|search| {
            &**search as &dyn Fn(&str) -> Result<meow_tool_misc::web::WebSearchResult, String>
        });
        ctx.web_fetch = self.web_fetch.as_ref().map(|fetch| {
            &**fetch as &dyn Fn(&str) -> Result<meow_tool_misc::web::WebFetchOutcome, String>
        });
        ctx.diagnostics = self.diagnostics.as_ref().map(|backend| {
            let runner: &dyn Fn(&DiagnosticsRequest) -> meow_tool_misc::ToolResult = &**backend;
            runner
        });
        ctx.context_usage = self
            .context_usage_source
            .as_ref()
            .and_then(|source| source())
            .or_else(|| self.context_usage.clone());
        ctx.context_state = self.context_state;
        // `ask_answers` 留空：`ask_user` 在上面已经挡掉了，这里只是把默认值写明确。
        ctx.ask_answers = Vec::new();
        meow_tool_misc::execute_tool(&call.name, &input, &ctx)
            .map(|result| ToolOutcome::text(result.output, result.ok))
    }

    fn session_search_options(&self) -> Option<SessionSearchOptions> {
        let sessions_dir = self
            .sessions_dir
            .clone()
            .or_else(|| infer_sessions_dir(&self.workspace))?;
        Some(SessionSearchOptions {
            sessions_dir,
            exclude_session_id: self.exclude_session_id.clone(),
        })
    }
}

/// `diagnostics` 的生产后端：`meow-lsp` 的扫描是 async，而 `ToolRunner::execute` 同步
/// 且跑在 `session_actor` 的 current-thread runtime 上（在本线程 `block_on` 会死锁）。
/// 与 `mcp_tools` / `web_tools` 同一套办法：一条专用线程 + 自己的 current-thread runtime，
/// 调用方投递命令并同步等回执。工作区在构造时绑定。
pub fn lsp_diagnostics_backend(workspace: &Path) -> DiagnosticsBackend {
    let workspace = workspace.to_string_lossy().into_owned();
    Arc::new(move |request: &DiagnosticsRequest| {
        let (reply, receiver) = std_mpsc::channel();
        let command = DiagnosticsCommand::Run {
            workspace: workspace.clone(),
            target: request.target.clone(),
            max_results: request.max_results.clone(),
            allow_outside_workspace: request.allow_outside_workspace,
            reply,
        };
        let sent = diagnostics_worker()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .send(command);
        if sent.is_err() {
            return meow_tool_misc::ToolResult::output_first("diagnostics host is gone.", false);
        }
        match receiver.recv() {
            Ok(result) => meow_tool_misc::ToolResult::output_first(result.output, result.ok),
            Err(_) => meow_tool_misc::ToolResult::output_first("diagnostics host is gone.", false),
        }
    })
}

enum DiagnosticsCommand {
    Run {
        workspace: String,
        target: String,
        max_results: Option<Value>,
        allow_outside_workspace: bool,
        reply: std_mpsc::Sender<meow_lsp::ToolResult>,
    },
}

/// 进程级诊断线程（LSP manager 是进程级单例，runtime 必须比单次调用活得久）。
fn diagnostics_worker() -> &'static Mutex<std_mpsc::Sender<DiagnosticsCommand>> {
    static WORKER: OnceLock<Mutex<std_mpsc::Sender<DiagnosticsCommand>>> = OnceLock::new();
    WORKER.get_or_init(|| {
        let (sender, receiver) = std_mpsc::channel::<DiagnosticsCommand>();
        std::thread::Builder::new()
            .name("meow-diagnostics".to_owned())
            .spawn(move || {
                let runtime = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => runtime,
                    Err(_) => return,
                };
                while let Ok(command) = receiver.recv() {
                    let DiagnosticsCommand::Run {
                        workspace,
                        target,
                        max_results,
                        allow_outside_workspace,
                        reply,
                    } = command;
                    let result = runtime.block_on(meow_lsp::run_diagnostics_tool(
                        meow_lsp::DiagnosticsToolInput {
                            workspace,
                            target,
                            max_results,
                            allow_outside_workspace,
                            signal: None,
                        },
                    ));
                    let _ = reply.send(result);
                }
            })
            .expect("诊断线程应能启动");
        Mutex::new(sender)
    })
}

/// Node 的 `homeDir || os.homedir()`：user 层记忆落在 `<home>/.meowcode/memory/`。
///
/// 桌面端把 `MEOWCODE_HOME_DIR` 注入给 Node 与 Rust 两个进程，缺省回落平台 home——口径与
/// [`crate::config::Config::from_env`] 一致（那边是私有函数，不能复用）。
pub fn default_home_dir() -> PathBuf {
    std::env::var("MEOWCODE_HOME_DIR")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
                .map(PathBuf::from)
                .unwrap_or_default()
        })
}

/// `session_search` 的会话目录：只认「工作区父目录下的 `sessions/`」这一层布局。
///
/// 契约脚本与演练根都是 `root/workspace` + `root/sessions`（`MEOWCODE_SESSIONS_DIR =
/// join(root, "sessions")`、`MEOWCODE_WORKSPACE = join(root, "workspace")`）。不往上多找几层：
/// 真实部署（桌面端 `%APPDATA%\MeowCode\agent\sessions`）没有可靠的推断依据，多找只会把
/// `%TEMP%\sessions` 这类无关目录认成会话库。目录不存在也算「推断不出来」。
fn infer_sessions_dir(workspace: &Path) -> Option<PathBuf> {
    let candidate = workspace.parent()?.join("sessions");
    candidate.is_dir().then_some(candidate)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "meow-server-tool-misc-{}-{tag}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn call(name: &str, arguments: &str) -> ToolCallInput {
        ToolCallInput {
            id: "call-1".to_owned(),
            name: name.to_owned(),
            arguments: arguments.to_owned(),
        }
    }

    fn git(cwd: &Path, rest: &[&str]) {
        let output = std::process::Command::new("git")
            .args(["--no-pager", "-c", "core.quotepath=false"])
            .args(rest)
            .current_dir(cwd)
            .output()
            .expect("contract 测试同款前提：git 必须在 PATH 上");
        assert!(
            output.status.success(),
            "git {rest:?} 失败: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn update_plan_returns_the_execute_tool_receipt() {
        let root = temp_dir("update-plan");
        let tools = MiscTools::new(&root, &root, false);
        let outcome = tools
            .execute(&call(
                "update_plan",
                r#"{"steps":[{"title":"step","status":"pending"}]}"#,
            ))
            .expect("update_plan 属于本批");
        assert!(outcome.ok);
        // 计划真正落盘 / 发 `plan_updated` 是 runtime 的事（`runtime.ts:9005`），
        // 工具层只回这句确认（`tools.ts:1799`）。
        assert_eq!(
            outcome.output,
            "Plan updates are handled by the agent runtime."
        );
        // 畸形 JSON 按空对象（宿主沿用 `tool_exec` 的口径），工具照样回同一句。
        let malformed = tools
            .execute(&call("update_plan", "{not json"))
            .expect("update_plan 属于本批");
        assert!(malformed.ok);
        assert_eq!(malformed.output, outcome.output);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn context_status_rejects_an_unknown_action_with_the_node_text() {
        let root = temp_dir("context-status-reject");
        let tools = MiscTools::new(&root, &root, false);
        let outcome = tools
            .execute(&call("context_status", r#"{"action":"bogus"}"#))
            .expect("context_status 属于本批");
        assert!(!outcome.ok);
        assert!(
            outcome.output.starts_with(
                "Tool call rejected (invalid_arguments).\n\
                 Tool: context_status\n\
                 Reason: argument \"action\" must be one of: status, compact."
            ),
            "{}",
            outcome.output
        );
        assert!(
            outcome
                .output
                .contains(r#"Arguments received: {"action":"bogus"}"#),
            "{}",
            outcome.output
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn context_status_reports_the_usage_panel() {
        let root = temp_dir("context-status-status");
        let tools = MiscTools::new(&root, &root, false);
        let outcome = tools
            .execute(&call("context_status", "{}"))
            .expect("context_status 属于本批");
        assert!(outcome.ok);
        // 没有注入用量锚点时按 `ContextUsage::default()` 作答（窗口未知）。
        assert_eq!(
            outcome.output,
            "Context usage: 0 tokens used (context window unknown) [estimated]\n\
             Breakdown: system 0, tool schemas 0, skills 0, conversation 0, other 0 (estimated).\n\
             Recommendation: enough headroom for now."
        );

        let usage = ContextUsage {
            used_tokens: 1234.0,
            context_window: Some(200_000.0),
            source: "usage".to_owned(),
            ..Default::default()
        };
        let with_usage = tools.clone().with_context_usage(usage);
        let outcome = with_usage
            .execute(&call("context_status", "{}"))
            .expect("context_status 属于本批");
        assert_eq!(
            outcome.output.lines().next().unwrap_or_default(),
            "Context usage: 1234 tokens used of 200000 (1% used, 198766 remaining) [provider-reported]"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn context_status_compact_answers_from_the_turn_state() {
        let root = temp_dir("context-status-compact");
        let tools = MiscTools::new(&root, &root, false);
        // 默认：回合在跑且至少有当前用户消息 → 安排压缩（回合线程在工具批次后消费请求位）。
        assert_eq!(
            tools
                .execute(&call("context_status", r#"{"action":"compact"}"#))
                .expect("context_status 属于本批")
                .output,
            "Context compaction scheduled: it will run at the next safe point (after the current tool batch), before the next model request. Keep working; no need to wait or poll."
        );
        let empty = tools.clone().with_context_state(ContextStatusState {
            has_active_turn: true,
            compacting: false,
            has_uncompacted_messages: false,
        });
        assert_eq!(
            empty
                .execute(&call("context_status", r#"{"action":"compact"}"#))
                .expect("context_status 属于本批")
                .output,
            "Nothing to compact yet."
        );
        let compacting = tools.clone().with_context_state(ContextStatusState {
            has_active_turn: true,
            compacting: true,
            has_uncompacted_messages: true,
        });
        assert_eq!(
            compacting
                .execute(&call("context_status", r#"{"action":"compact"}"#))
                .expect("context_status 属于本批")
                .output,
            "Context compaction is already running."
        );
        let idle = tools.with_context_state(ContextStatusState::default());
        assert_eq!(
            idle.execute(&call("context_status", r#"{"action":"compact"}"#))
                .expect("context_status 属于本批")
                .output,
            "No active turn: use the compact command (POST /session/compact) instead."
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn memory_write_then_read_round_trips() {
        let root = temp_dir("memory");
        let workspace = root.join("workspace");
        let home = root.join("home");
        std::fs::create_dir_all(&workspace).expect("建工作区");
        std::fs::create_dir_all(&home).expect("建 home");
        let tools = MiscTools::new(&workspace, &home, false);

        let written = tools
            .execute(&call(
                "memory_write",
                r#"{"scope":"project","name":"alpha","description":"first fact","content":"body text\n"}"#,
            ))
            .expect("memory_write 属于本批");
        assert!(written.ok, "{}", written.output);
        assert_eq!(
            written.output,
            "Saved project memory \"alpha\" (index updated)."
        );

        let read = tools
            .execute(&call(
                "memory_read",
                r#"{"scope":"project","name":"alpha"}"#,
            ))
            .expect("memory_read 属于本批");
        assert!(read.ok, "{}", read.output);
        assert!(
            read.output.contains("description: first fact"),
            "{}",
            read.output
        );
        assert!(read.output.ends_with("body text\n"), "{}", read.output);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn git_status_reads_a_temp_repository() {
        let workspace = temp_dir("git-status");
        git(&workspace, &["init", "-q", "-b", "main"]);
        std::fs::write(workspace.join("README.md"), "hello\n").expect("写文件");
        git(&workspace, &["add", "README.md"]);

        let tools = MiscTools::new(&workspace, workspace.parent().unwrap(), false);
        let outcome = tools
            .execute(&call("git", r#"{"action":"status"}"#))
            .expect("git 属于本批");
        assert!(outcome.ok, "{}", outcome.output);
        let name = workspace.file_name().unwrap().to_string_lossy();
        assert!(
            outcome.output.starts_with(&format!("repo {name} on main")),
            "{}",
            outcome.output
        );
        assert!(outcome.output.contains("staged (1):"), "{}", outcome.output);
        assert!(outcome.output.contains("README.md"), "{}", outcome.output);
        let _ = std::fs::remove_dir_all(&workspace);
    }

    #[test]
    fn session_search_uses_the_sibling_sessions_directory() {
        let root = temp_dir("session-search");
        let workspace = root.join("workspace");
        std::fs::create_dir_all(&workspace).expect("建工作区");
        std::fs::create_dir_all(root.join("sessions")).expect("建会话目录");

        let tools = MiscTools::new(&workspace, &root, false);
        let outcome = tools
            .execute(&call("session_search", r#"{"query":"needle"}"#))
            .expect("会话目录能推断出来时 session_search 属于本批");
        assert!(outcome.ok, "{}", outcome.output);
        assert!(
            outcome
                .output
                .starts_with("No past sessions in this workspace matched \"needle\" (scanned 0)."),
            "{}",
            outcome.output
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn session_search_stays_unwired_without_a_sessions_directory() {
        let root = temp_dir("no-sessions");
        let workspace = root.join("workspace");
        std::fs::create_dir_all(&workspace).expect("建工作区");
        let tools = MiscTools::new(&workspace, &root, false);
        assert!(
            tools
                .execute(&call("session_search", r#"{"query":"x"}"#))
                .is_none()
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn only_wired_tools_are_handled() {
        let root = temp_dir("unwired");
        let tools = MiscTools::new(&root, &root, false);
        for (name, arguments) in [
            ("read_file", r#"{"path":"a.txt"}"#),
            // 回合里没有交互答案表，见模块文档「刻意不接」。
            ("ask_user", r#"{"questions":[]}"#),
            ("diagnostics", "{}"),
            ("web_search", r#"{"query":"x"}"#),
            ("web_fetch", r#"{"url":"https://example.com"}"#),
            ("nope", "{}"),
        ] {
            assert!(
                tools.execute(&call(name, arguments)).is_none(),
                "{name} 不该被本批接走"
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `context_status` 读回合循环写的实时用量单元，而不是固定的 0。
    #[test]
    fn context_status_reads_the_live_usage_source() {
        use meow_tool_misc::misc::{ContextBreakdown, ContextUsage};
        let root = temp_dir("live-usage");
        let tools = MiscTools::new(&root, &root, false).with_context_usage_source(Arc::new(|| {
            Some(ContextUsage {
                used_tokens: 1234.0,
                context_window: Some(2000.0),
                source: "usage".to_owned(),
                breakdown: ContextBreakdown::default(),
                message_detail: None,
                recommended_compaction: false,
            })
        }));
        let outcome = tools
            .execute(&call("context_status", "{}"))
            .expect("context_status is part of this batch");
        assert!(
            outcome.output.contains("1234 tokens used of 2000"),
            "{}",
            outcome.output
        );
        assert!(
            outcome.output.contains("[provider-reported]"),
            "{}",
            outcome.output
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
