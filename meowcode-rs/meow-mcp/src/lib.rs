//! MeowCode 的 MCP 客户端（对齐 `src/plugins/mcp.ts` 与 `src/plugins/mcp-oauth.ts`）。
//!
//! # 迁移范围
//!
//! | 档位 | 内容 | 状态 |
//! |------|------|------|
//! | 纯函数 | `expandEnvTemplates` / `unresolvedEnvVars` / `readMcpConfig` / `clipMcpText` / `sanitizeMcpSchema` / `toToolDefinition` / `mcpContentToResult` / `isUnauthorizedError` + `McpManager` 的状态形状与配置合并 | 已迁 |
//! | 传输 | `createStdioOrHttpClient`（stdio / Streamable HTTP / SSE）与 `McpManager` 的 start / listTools / callTool / listResources / readResource / restart / dispose / authorize / revoke | 已迁 |
//! | OAuth | `mcp-oauth.ts` 的 token 文件层（定位 / issuer 校验 / `tokens()` / `clearTokens()` / 原子写盘） | 已迁 |
//! | OAuth | 交互式授权（`prepare()` 的回环监听 + CIMD 探测、`ensureAuthorized()` 的发现 / DCR / PKCE / 拉浏览器 / 换 token、401 自动刷新） | **未迁**，显式报「未迁」错误 |
//!
//! # 契约
//!
//! - 录制与比对：`node scripts/rust-mcp-contract.mjs record` 用 Node 的 `dist/plugins/mcp.js`
//!   连本地假 MCP 服务器（`meowcode-rs/fixtures/mcp/fake-mcp-server.mjs`）录下
//!   `statuses()` / 工具定义 / `callTool` / `listResources` / `readResource` / 超时 / 断连，
//!   纯函数另录逐字节用例；Rust 侧 `tests/` 连同一台假服务器并与录制逐字节比对。
//! - 全程零真实网络：假服务器只监听 127.0.0.1。
//!
//! # 与 Node 的已知偏差
//!
//! 1. **zod 的结果校验文案**：Node 用 zod 校验 `tools/list` / `tools/call` / `resources/*` 的结果，
//!    不合规时报错文案是 zod 的 issue 数组；Rust 校验同一批结构性要求（`inputSchema.type` 必须是
//!    `object`、`image`/`audio` 必须带 `mimeType`、`resource_link` 必须带 `name`、blob 必须是合法
//!    base64……），但文案是自写的。**判定一致，文案不同。**
//! 2. **`structuredContent` 的 JSON Schema 校验**：SDK 用 Ajv 按工具的 `outputSchema` 校验
//!    `structuredContent`；Rust 只复刻了「有 outputSchema 却没回 structuredContent」这一条报错，
//!    完整的 schema 校验未迁。
//! 3. **V8 的 `JSON.parse` 报错文案**：`readMcpConfig` 的告警只保证
//!    `<file>: invalid JSON (` 前缀与条数一致，尾部文案未逐字复刻。
//! 4. **UTF-16 切点劈开代理对**：`clipMcpText` 的硬切按 UTF-16 码元切；切点落在 emoji 中间时
//!    Rust 回退到代理对起点（`String` 存不了孤立代理），Node 会留下半个代理。
//! 5. **重定向**：`fetchWithinOrigin` 的同源重定向跟随与 `unfollowedRedirect` 文案未迁，
//!    非 2xx（含 3xx）一律按 `Error POSTing to endpoint: <body>` 失败。
//! 6. **stdio 的 kill 分级**：Node 是 `stdin.end()` → 2s → `SIGTERM` → 2s → `SIGKILL`；
//!    Rust 在 Unix 上没有 SIGTERM（未引 libc），两段等待之后直接 kill。
//! 7. **落盘路径的边界校验**：`persistToolOutput` 没有走 `paths.ts` 的 realpath / junction 校验，
//!    只按 `canonicalize(workspace)` 拼 `.meowcode/tool-output/`。
//! 8. **`fitDynamicDefinition`**：注册动态工具时按 token 上限改写描述的那一层未迁。
//! 9. **SSE 传输**：`createStdioOrHttpClient` 从不选它（Node 只有 stdio 与 Streamable HTTP），
//!    它按 MCP 规范实现，只做 Rust 自测，不与 Node 录制比对。
//! 10. **stdio 可执行文件不存在**：Node 在 Windows 上经 cross-spawn 的 cmd shim 起进程、进程立刻退出，
//!     initialize 因此以 `MCP error -32000: Connection closed` 失败；Rust 直接 spawn 失败，报
//!     `spawn <command> ENOENT`。这条平台相关，没进契约。

pub mod client;
pub mod config;
pub mod content;
pub mod errors;
pub mod factory;
pub mod js;
pub mod jsonrpc;
pub mod manager;
pub mod oauth;
pub mod output;
pub mod registry;
pub mod schema;
pub mod text;
pub mod transport;
pub mod url;

pub use client::{JsonRpcClient, McpClient, RequestOptions};
pub use config::{
    McpConfigRead, McpServerConfig, expand_env_templates, expansion_fingerprint, json_equal,
    read_mcp_config, unresolved_env_vars,
};
pub use content::{ToolImage, ToolResult, mcp_content_to_result};
pub use errors::{
    ErrorProbe, McpAuthRequiredError, McpFailure, ProbeSpec, is_unauthorized_error,
    is_unauthorized_probe,
};
pub use factory::{DefaultClientFactory, create_stdio_or_http_client};
pub use manager::{
    CALL_TOOL_DEFAULT_TIMEOUT_MS, ClientFactory, LIST_TOOLS_TIMEOUT_MS, LogLevel, MAX_RECONNECTS,
    MAX_RESOURCE_TEXT_CHARS, McpManager, McpManagerOptions, McpServerState, ServerStatus,
};
pub use oauth::{
    DefaultOAuthProviderFactory, OAuthProvider, OAuthProviderFactory, StoredOAuthState,
    TokenFileOAuthProvider, default_home_dir, sanitize_server_name, token_file_path,
};
pub use registry::{
    DynamicTool, MemoryToolRegistry, SideEffects, ToolContract, ToolExecutor, ToolRegistry,
};
pub use schema::{sanitize_mcp_schema, to_tool_definition};
pub use text::clip_mcp_text;
pub use transport::{Transport, TransportEvent};
