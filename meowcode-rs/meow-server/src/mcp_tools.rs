//! MCP 工具的宿主装配：连接、注册、模型可见清单与按名路由。
//!
//! 对齐 Node 的四处接缝：
//!
//! - **连接时机**：`src/plugins/index.ts:53-74` 在插件系统创建时 `new McpManager()` 并
//!   `mcp.start(servers)`（`:66`），server 启动用 `blockOnMcp: false` 把它放到后台
//!   （`src/server/server.ts:774-782`），首个模型请求前由 `AgentRuntime` 的
//!   `awaitMcpReadyOnce()`（`src/agent/runtime.ts:10015-10025`，调用点 `:4598`）等它，
//!   上限 10s。Rust 侧由 [`McpTools::start`] 一次性完成「连接 + 注册」，调用方在装配
//!   宿主时同步等它返回；[`McpTools::connect`] 走 `readMcpConfig` 同款的两层配置合并。
//! - **注册**：`src/plugins/mcp.ts:798-859` 的 `connectServer` 在 `listTools` 之后把每个
//!   工具以 `mcp__<server>__<tool>` 注册进 `tools.ts` 的动态表（`:843-852`），
//!   `requiresApproval: config.trust === false`（`:673`），契约按 `annotations.readOnlyHint`
//!   （`:840-841`）。Rust 侧复用 `meow-mcp` 的 `McpManager`，它的 `ToolRegistry` 换成
//!   `RegistryAdapter`——落进 `meow-tool-shared` 的 `DynamicToolRegistry`，于是注册时的
//!   定义裁剪（`fitDynamicDefinition`）、延迟展示 / `tool_search` 提升、retired 名单都与
//!   `src/agent/tools.ts` 同一份实现。
//! - **模型可见清单**：`src/agent/tools.ts:1232-1256` 的 `listDynamicToolDefinitions`
//!   默认把 MCP 工具放进 deferred（schema 不进 `tools` 段），只有 `tool_search` 命中后
//!   `promoteDynamicTool`（`:1193-1207`）才在下一轮请求里出现；`runtime.ts:2193-2196`
//!   把可见定义按名字升序追加在内置工具之后。Rust 侧 [`McpTools::definitions`] 返回同一份
//!   可见列表，[`crate::turn_host::ServerTurnHost::tools`] 负责追加。
//! - **调用 / 失败文案**：动态工具优先、retired 次之、`tool_search` 再次
//!   （`src/agent/tools.ts:1469-1481`）；server 断开后工具被摘掉并记进 retired
//!   （`src/plugins/mcp.ts:886-891`），模型再调时回
//!   `Tool "…" is temporarily unavailable (its MCP server disconnected or was removed). …`；
//!   `McpManager.callTool` 在 client 已空时回 `MCP server "…" is not connected.`
//!   （`src/plugins/mcp.ts:538`），经 [`McpTools::call_server`] 暴露。
//!
//! # 线程模型
//!
//! `meow-core` 的 `ToolRunner::execute` 是同步的，而 MCP 调用是异步的，且回合跑在
//! `session_actor` 的 current-thread runtime 上——在那个线程里 `block_on` 会死锁。
//! 所以 MCP 的 manager 与全部 client 都放在一条**专用线程**上（自己的 current-thread
//! runtime），宿主线程通过命令通道投递调用并同步等结果；连接 / 注册也在那条线程上完成，
//! 传输的读任务因此始终有人驱动。
//!
//! # 已知偏差
//!
//! 1. **审批门禁**：`trust: false` 的 MCP 工具在 Node 里会进 `requiresApproval`
//!    （`runtime.ts:9116`），`ask` 模式逐条弹审批。Rust 的门禁在 `meow-core` 的
//!    `APPROVAL_TOOLS`（宿主改不了），所以这类工具在 `ask` 模式下不会弹审批。
//!    只读模式不受影响：Node 对 `mcp__*` 一律拦截（`runtime.ts:9139-9142`），这里照抄。
//! 2. **图片附件**：`mcpContentToResult` 会把 image/audio 块塞进 `ToolResult.images`
//!    （`src/plugins/mcp.ts:300-318`），`meow-core` 的 tool 消息只写 `output` 文本，
//!    所以附件在回合里丢失（文本摘要行仍在）。
//! 3. **回合内提升**：Node 每轮请求都重算工具表（`runtime.ts:2193`），`tool_search`
//!    命中后下一轮就能看到 schema；Rust 的 `TurnPlan.tools` 一个回合固定，提升只影响
//!    下一次 `tools()` 调用（下一回合）。
//! 4. **取消**：Node 把回合的 `AbortSignal` 透传给 `callTool`；这里没有回合级信号，
//!    调用只在宿主级超时（`timeoutMs`，默认 60s）与 server 断连时结束。
//! 5. **流中提前执行**：Node 对 `readOnlyHint === true` 的 MCP 工具在参数闭合时就启动
//!    （`runtime.ts:5726-5738` 的 `startEarlyToolRun` → `isToolParallelSafe`）；
//!    `meow-core` 的 `close_ready_calls` 只认它自己的只读名单，所以 MCP 只读工具要等
//!    流结束才执行，`tool_started` 相对 `usage` 的位置可能不同。结果内容不受影响。

use std::path::{Path, PathBuf};
use std::sync::mpsc as std_mpsc;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use meow_core::tools::{ToolCallInput, ToolOutcome};
use meow_mcp::config::{EnvFn, McpServerConfig, read_mcp_config};
use meow_mcp::content::ToolResult as McpToolResult;
use meow_mcp::factory::DefaultClientFactory;
use meow_mcp::manager::{CALL_TOOL_DEFAULT_TIMEOUT_MS, LogLevel, McpManager, McpManagerOptions};
use meow_mcp::oauth::{DefaultOAuthProviderFactory, OAuthProviderFactory};
use meow_mcp::registry::{
    DynamicTool as McpDynamicTool, ToolContract as McpToolContract, ToolExecutor, ToolRegistry,
};
use meow_providers::net::{CancelToken, ReqwestTransport};
use meow_tool_shared::{
    DynamicContract, DynamicExecutor, DynamicFuture, DynamicTool, DynamicToolRegistry, ToolResult,
    ToolRunOptions, execute_dynamic_tool, search_dynamic_tools, truncate_with_spill,
};
use serde_json::{Map, Value};

/// `mcp__<server>__<tool>` 的工具名前缀（`src/plugins/mcp.ts:831`）。
pub const MCP_TOOL_PREFIX: &str = "mcp__";

/// 这条工具名是否归 MCP 层管（含 server 断开后仍留在 retired 名单里的名字）。
pub fn is_mcp_tool_name(name: &str) -> bool {
    name.starts_with(MCP_TOOL_PREFIX)
}

/// `mcpContentToResult`（`src/plugins/mcp.ts:290-318`）→ `meow-tool-shared::ToolResult`。
fn content_result(result: McpToolResult) -> ToolResult {
    let mut fields = Map::new();
    fields.insert("output".to_owned(), Value::String(result.output));
    fields.insert("ok".to_owned(), Value::Bool(result.ok));
    if !result.images.is_empty() {
        fields.insert(
            "images".to_owned(),
            Value::Array(
                result
                    .images
                    .iter()
                    .map(|image| {
                        let mut entry = Map::new();
                        entry.insert("data".to_owned(), Value::String(image.data.clone()));
                        entry.insert(
                            "mimeType".to_owned(),
                            Value::String(image.mime_type.clone()),
                        );
                        Value::Object(entry)
                    })
                    .collect(),
            ),
        );
    }
    ToolResult { fields }
}

/// `meow-mcp::DynamicTool` 的执行体 → `meow-tool-shared` 的 `DynamicExecutor`。
///
/// manager 在注册时已经把 `callTool(server, tool, input, signal)` 封进了这个闭包
/// （`meow-mcp/src/manager.rs` 的 `connect_and_register`），这里只补两件事：
/// `(input ?? {})` 的归一（`src/plugins/mcp.ts:848`）与 `AbortSignal → CancelToken` 的桥。
struct McpExecutor {
    call: ToolExecutor,
}

impl DynamicExecutor for McpExecutor {
    fn execute<'a>(
        &'a self,
        input: Option<&'a Value>,
        _workspace: &'a Path,
        options: ToolRunOptions,
    ) -> DynamicFuture<'a> {
        // `(input ?? {})`：null / undefined 都归一成空对象，其余原样。
        let input = match input {
            None | Some(Value::Null) => Value::Object(Map::new()),
            Some(value) => value.clone(),
        };
        let call = self.call.clone();
        Box::pin(async move {
            let token = CancelToken::new();
            let signal = options.signal.clone();
            let future = call(input, String::new(), Some(token.clone()));
            match signal {
                Some(signal) if signal.aborted() => {
                    token.cancel();
                    Ok(content_result(future.await))
                }
                Some(signal) => {
                    let aborted = signal.wait_aborted();
                    tokio::pin!(future);
                    tokio::pin!(aborted);
                    tokio::select! {
                        result = &mut future => Ok(content_result(result)),
                        _ = &mut aborted => {
                            token.cancel();
                            Ok(content_result(future.await))
                        }
                    }
                }
                None => Ok(content_result(future.await)),
            }
        })
    }
}

/// `meow-mcp` 的注册表落到 `meow-tool-shared` 的 `DynamicToolRegistry`。
///
/// `McpManager` 只依赖 `has` / `register` / `unregister` / `names` / `requires_approval`
/// 五个动作；注册进去的定义、契约、retired 名单都由共享注册表维护，宿主读的也是同一份。
struct RegistryAdapter {
    inner: Arc<Mutex<DynamicToolRegistry>>,
}

fn dynamic_contract(contract: &McpToolContract) -> DynamicContract {
    DynamicContract {
        read_only: contract.read_only,
        parallel_safe: contract.parallel_safe,
        side_effects: Value::String(contract.side_effects.as_str().to_owned()),
        timeout_ms: Some(contract.timeout_ms.unwrap_or(CALL_TOOL_DEFAULT_TIMEOUT_MS) as f64),
        args: None,
    }
}

impl ToolRegistry for RegistryAdapter {
    fn has(&self, name: &str) -> bool {
        self.inner
            .lock()
            .expect("MCP 注册表未被毒化")
            .has_dynamic_tool(name)
    }

    fn register(&self, tool: McpDynamicTool) -> Result<(), String> {
        let contract = dynamic_contract(&tool.contract);
        let executor = Arc::new(McpExecutor {
            call: tool.execute.clone(),
        });
        let mut registry = self.inner.lock().expect("MCP 注册表未被毒化");
        let outcome = registry.register_dynamic_tool(
            &tool.name,
            DynamicTool {
                definition: tool.definition,
                requires_approval: tool.requires_approval,
                contract: Some(contract),
                executor,
            },
        )?;
        if outcome.ok {
            Ok(())
        } else {
            Err(outcome.error.unwrap_or_default())
        }
    }

    fn unregister(&self, name: &str) {
        self.inner
            .lock()
            .expect("MCP 注册表未被毒化")
            .unregister_dynamic_tool(name);
    }

    fn names(&self) -> Vec<String> {
        self.inner.lock().expect("MCP 注册表未被毒化").tool_names()
    }

    fn requires_approval(&self, name: &str) -> Option<bool> {
        self.inner
            .lock()
            .expect("MCP 注册表未被毒化")
            .get(name)
            .map(|tool| tool.requires_approval)
    }
}

enum Command {
    /// 动态工具 / retired / `tool_search` 的统一入口（`executeTool` 的前三级）。
    Call {
        name: String,
        input: Option<Value>,
        workspace: PathBuf,
        reply: std_mpsc::Sender<ToolResult>,
    },
    /// 绕过注册表直接调 `McpManager.callTool`（server 未连接时的文案在这条路上）。
    CallServer {
        server: String,
        tool: String,
        input: Value,
        reply: std_mpsc::Sender<ToolResult>,
    },
    Statuses {
        reply: std_mpsc::Sender<Value>,
    },
    Dispose {
        reply: std_mpsc::Sender<()>,
    },
    /// 只给 `Drop` 用：拆连接并结束命令循环（否则 join 会等一个永远不关的通道）。
    Shutdown {
        reply: std_mpsc::Sender<()>,
    },
}

/// MCP 工具宿主：连接、注册、可见清单、按名路由。
pub struct McpTools {
    registry: Arc<Mutex<DynamicToolRegistry>>,
    commands: tokio::sync::mpsc::UnboundedSender<Command>,
    thread: Mutex<Option<JoinHandle<()>>>,
    /// 连接完成时的 `statuses()` 快照（`/plugins` 的 MCP 区块可直接用）。
    statuses: Value,
}

impl McpTools {
    /// 连接并注册全部启用的 server（`McpManager.start`）。
    ///
    /// 阻塞到 `start` 返回：与 Node 的 `blockOnMcp: true` 同口径；需要后台启动的调用方
    /// 自己开线程调它。`home_dir` 是 OAuth token 与 user 层 `mcp.json` 的根。
    pub fn start(servers: Vec<(String, McpServerConfig)>, home_dir: &Path) -> Result<Self, String> {
        let registry = Arc::new(Mutex::new(DynamicToolRegistry::new()));
        let adapter = Arc::new(RegistryAdapter {
            inner: registry.clone(),
        });
        let (commands, mut receiver) = tokio::sync::mpsc::unbounded_channel::<Command>();
        let (ready_tx, ready_rx) = std_mpsc::channel::<Result<Value, String>>();
        let home = home_dir.to_string_lossy().into_owned();
        let registry_for_thread = registry.clone();
        let thread = std::thread::Builder::new()
            .name("meow-mcp".to_owned())
            .spawn(move || {
                let runtime = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => runtime,
                    Err(error) => {
                        let _ = ready_tx.send(Err(error.to_string()));
                        return;
                    }
                };
                runtime.block_on(async move {
                    let env: EnvFn = Arc::new(|name: &str| std::env::var(name).ok());
                    let http = match ReqwestTransport::new(None) {
                        Ok(http) => http,
                        Err(error) => {
                            let _ = ready_tx.send(Err(error.to_string()));
                            return;
                        }
                    };
                    let oauth: Arc<dyn OAuthProviderFactory> =
                        Arc::new(DefaultOAuthProviderFactory::new(env.clone()));
                    let factory = Arc::new(DefaultClientFactory {
                        env: env.clone(),
                        http: Arc::new(http),
                        oauth: oauth.clone(),
                        home_dir: home.clone(),
                    });
                    let manager = McpManager::new(McpManagerOptions {
                        registry: adapter,
                        factory,
                        env,
                        oauth,
                        home_dir: Some(home),
                        reconnect_delays: vec![1_000, 4_000, 16_000],
                    });
                    manager
                        .start(
                            servers,
                            Some(Arc::new(|level: LogLevel, message: String| {
                                if level != LogLevel::Info {
                                    eprintln!("[mcp] {message}");
                                }
                            })),
                        )
                        .await;
                    let _ = ready_tx.send(Ok(manager.statuses()));
                    while let Some(command) = receiver.recv().await {
                        match command {
                            Command::Call {
                                name,
                                input,
                                workspace,
                                reply,
                            } => {
                                let result =
                                    dispatch(&registry_for_thread, &name, input, &workspace).await;
                                let _ = reply.send(result);
                            }
                            Command::CallServer {
                                server,
                                tool,
                                input,
                                reply,
                            } => {
                                let result = manager.call_tool(&server, &tool, input, None).await;
                                let _ = reply.send(content_result(result));
                            }
                            Command::Statuses { reply } => {
                                let _ = reply.send(manager.statuses());
                            }
                            Command::Dispose { reply } => {
                                manager.dispose().await;
                                let _ = reply.send(());
                            }
                            Command::Shutdown { reply } => {
                                manager.dispose().await;
                                let _ = reply.send(());
                                break;
                            }
                        }
                    }
                    // 通道关闭（宿主被 drop 且没发 Dispose）：兜底拆连接，别把子进程留下
                    manager.dispose().await;
                });
            })
            .map_err(|error| error.to_string())?;

        match ready_rx.recv() {
            Ok(Ok(statuses)) => Ok(Self {
                registry,
                commands,
                thread: Mutex::new(Some(thread)),
                statuses,
            }),
            Ok(Err(error)) => {
                let _ = thread.join();
                Err(error)
            }
            Err(_) => {
                let _ = thread.join();
                Err("the MCP runtime stopped before connecting".to_owned())
            }
        }
    }

    /// `readMcpConfig({ workspace, homeDir })` + [`McpTools::start`]。
    pub fn connect(workspace: &Path, home_dir: &Path) -> Result<Self, String> {
        let read = read_mcp_config(&workspace.to_string_lossy(), &home_dir.to_string_lossy());
        for error in &read.errors {
            eprintln!("[mcp] {error}");
        }
        Self::start(read.servers, home_dir)
    }

    /// `listDynamicToolDefinitions()`：按名字升序的**可见**定义（deferred 的不在内）。
    pub fn definitions(&self) -> Vec<Value> {
        self.registry
            .lock()
            .expect("MCP 注册表未被毒化")
            .list_dynamic_tool_definitions()
            .unwrap_or_default()
    }

    /// 当前在册的工具名（注册顺序）。
    pub fn tool_names(&self) -> Vec<String> {
        self.registry
            .lock()
            .expect("MCP 注册表未被毒化")
            .tool_names()
    }

    /// 连接完成时的 `statuses()` 快照。
    pub fn statuses(&self) -> Value {
        self.statuses.clone()
    }

    /// 当前状态（含断连后的变化）。
    pub fn live_statuses(&self) -> Value {
        let (reply, receiver) = std_mpsc::channel();
        if self.commands.send(Command::Statuses { reply }).is_err() {
            return Value::Object(Map::new());
        }
        receiver
            .recv()
            .unwrap_or_else(|_| Value::Object(Map::new()))
    }

    /// `promoteDynamicTool(name)`（`src/agent/tools.ts:1196`）：返回是否发生了提升。
    pub fn promote(&self, name: &str) -> bool {
        self.registry
            .lock()
            .expect("MCP 注册表未被毒化")
            .promote_dynamic_tool(name)
    }

    /// 是否在 deferred 名单里（诊断 / 测试）。
    pub fn is_deferred(&self, name: &str) -> bool {
        self.registry
            .lock()
            .expect("MCP 注册表未被毒化")
            .is_deferred(name)
    }

    /// 是否命中 retired 名单（server 断开后仍留在会话快照里的名字）。
    pub fn is_retired(&self, name: &str) -> bool {
        self.registry
            .lock()
            .expect("MCP 注册表未被毒化")
            .is_retired(name)
    }

    /// 这条工具名是否由 MCP 层接管：`mcp__*`、retired、`tool_search` 或在册动态工具。
    pub fn handles(&self, name: &str) -> bool {
        if is_mcp_tool_name(name) || name == "tool_search" {
            return true;
        }
        let registry = self.registry.lock().expect("MCP 注册表未被毒化");
        registry.has_dynamic_tool(name) || registry.is_retired(name)
    }

    /// `isToolParallelSafe`：动态工具优先，否则回落内置契约。
    pub fn is_parallel_safe(&self, name: &str) -> bool {
        self.registry
            .lock()
            .expect("MCP 注册表未被毒化")
            .is_tool_parallel_safe(name)
    }

    /// `isDynamicToolRequiringApproval`。
    pub fn requires_approval(&self, name: &str) -> Option<bool> {
        self.registry
            .lock()
            .expect("MCP 注册表未被毒化")
            .get(name)
            .map(|tool| tool.requires_approval)
    }

    /// `ToolRunner::execute` 的 MCP 分支：投递到 MCP 线程并同步等结果。
    pub fn execute(&self, call: &ToolCallInput, workspace: &Path) -> ToolOutcome {
        // 模型给的参数是 JSON 文本；解析失败按 `{}` 处理（与 `parse_arguments` 同口径）。
        let input = serde_json::from_str::<Value>(&call.arguments)
            .ok()
            .filter(|value| !value.is_null());
        let (reply, receiver) = std_mpsc::channel();
        let command = Command::Call {
            name: call.name.clone(),
            input,
            workspace: workspace.to_path_buf(),
            reply,
        };
        if self.commands.send(command).is_err() {
            return ToolOutcome::text("MCP host is gone.", false);
        }
        match receiver.recv() {
            Ok(result) => ToolOutcome::text(result.output(), result.ok()),
            Err(_) => ToolOutcome::text("MCP host is gone.", false),
        }
    }

    /// 直接调 `McpManager.callTool`（不经注册表）：server 未连接时的文案在这条路上。
    pub fn call_server(&self, server: &str, tool: &str, input: Value) -> ToolResult {
        let (reply, receiver) = std_mpsc::channel();
        let command = Command::CallServer {
            server: server.to_owned(),
            tool: tool.to_owned(),
            input,
            reply,
        };
        if self.commands.send(command).is_err() {
            return ToolResult::new("MCP host is gone.", false);
        }
        receiver
            .recv()
            .unwrap_or_else(|_| ToolResult::new("MCP host is gone.", false))
    }

    /// `dispose()`：拆全部连接（stdio 连带 kill 子进程）。幂等。
    pub fn dispose(&self) {
        let (reply, receiver) = std_mpsc::channel();
        if self.commands.send(Command::Dispose { reply }).is_ok() {
            let _ = receiver.recv();
        }
    }
}

impl Drop for McpTools {
    fn drop(&mut self) {
        let (reply, receiver) = std_mpsc::channel();
        if self.commands.send(Command::Shutdown { reply }).is_ok() {
            let _ = receiver.recv();
        }
        let handle = self.thread.lock().expect("MCP 线程锁未被毒化").take();
        if let Some(handle) = handle {
            let _ = handle.join();
        }
    }
}

/// `executeTool` 的前三级：动态工具 → retired → `tool_search`。
///
/// 内置工具不在这里（宿主已经先分派过读 / 写 / run_command）；落到最后一行只可能是
/// 一个谁都不认识的名字，文案与 `src/agent/tools.ts:1871` 一致。
async fn dispatch(
    registry: &Mutex<DynamicToolRegistry>,
    name: &str,
    input: Option<Value>,
    workspace: &Path,
) -> ToolResult {
    let dynamic = registry.lock().expect("MCP 注册表未被毒化").get(name);
    if let Some(dynamic) = dynamic {
        return match execute_dynamic_tool(
            name,
            &dynamic,
            input.as_ref(),
            workspace,
            ToolRunOptions::default(),
        )
        .await
        {
            Ok(result) => {
                // `executeTool` 对动态结果统一套 `truncateWithSpill`
                // （`src/agent/tools.ts:1470-1476`）。
                let shaped = truncate_with_spill(workspace, name, result.output(), None);
                let mut merged = result.with("output", Value::String(shaped.output));
                merged = merged.with("truncated", Value::Bool(shaped.truncated));
                if let Some(spilled) = shaped.spilled {
                    merged = merged.with("spilled", Value::String(spilled));
                }
                merged
            }
            Err(thrown) => ToolResult::new(&thrown.describe(), false),
        };
    }
    let retired = registry
        .lock()
        .expect("MCP 注册表未被毒化")
        .is_retired(name);
    if retired {
        return ToolResult::new(
            &format!(
                "Tool \"{name}\" is temporarily unavailable (its MCP server disconnected or was removed). Retry later or use another tool."
            ),
            false,
        );
    }
    if name == "tool_search" {
        let args = input.unwrap_or_else(|| Value::Object(Map::new()));
        let mut registry = registry.lock().expect("MCP 注册表未被毒化");
        return search_dynamic_tools(&mut registry, &args);
    }
    ToolResult::new(&format!("Unknown tool: {name}"), false)
}
