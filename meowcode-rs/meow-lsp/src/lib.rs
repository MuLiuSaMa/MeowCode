//! MeowCode 的 LSP 客户端与语言服务器管理（对齐 `src/lsp/`）。
//!
//! 模块划分与 Node 源一一对应：
//!
//! | Node | Rust |
//! |---|---|
//! | `framing.ts` | [`framing`] |
//! | `config.ts` | [`config`] |
//! | `format.ts` | [`format`] |
//! | `types.ts` | [`types`] |
//! | `client.ts` | [`client`] |
//! | `language-server.ts` | [`language_server`] |
//! | `typescript.ts` | [`typescript`] |
//! | `manager.ts` | [`manager`] |
//! | `tool.ts` | [`tool`] |
//!
//! [`js`] 与 [`path`] 是「与 Node 逐字节对齐」的基础件：数字写法、UTF-16 截断、`\s` 字符集、
//! 以及 `path.win32` / `path.posix` 的算法移植。

pub mod abort;
pub mod client;
pub mod config;
pub mod format;
pub mod framing;
pub mod js;
pub mod language_server;
pub mod manager;
pub mod path;
pub mod tool;
pub mod types;
pub mod typescript;

pub use abort::AbortSignal;
pub use client::{LspError, RequestOptions, RpcConnection, RpcError, RpcOptions, RpcProtocol};
pub use config::{
    LspConfig, LspServerConfig, LspServerRef, TypeScriptConfig, find_executable,
    is_typescript_file, load_lsp_config, resolve_typescript_server, server_for_file,
    supported_extensions,
};
pub use format::{
    FormatOptions, FormattedDiagnostics, format_lsp_feedback, format_tool_diagnostics,
};
pub use framing::{FrameError, FrameErrorKind, FrameParser, encode_frame};
pub use language_server::{LanguageServer, LanguageServerOptions};
pub use manager::{DiagnoseInput, LspManager, get_lsp_manager, reset_lsp_manager};
pub use tool::{DiagnosticsToolInput, ToolResult, run_diagnostics_tool};
pub use types::{LspDiagnostic, LspDiagnosticsResult, LspUnavailableError, Severity};
pub use typescript::{TypeScriptServer, TypeScriptServerOptions};

/// `path.win32` / `path.posix` 的平台分发入口（内部用）。
pub use path as node_path;
