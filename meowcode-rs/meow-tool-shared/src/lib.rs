//! `meow-tool-shared`：工具层的共享件与动态工具注册表
//! （对齐 `src/agent/tools.ts` 的输出整形 / 动态工具注册表 / `tool_search` / `executeTool` 分发骨架）。
//!
//! 移植范围（与 Node 的导出同名同口径）：
//! - 输出整形：[`truncate_output`] / [`truncate_middle`] / [`tool_result`] /
//!   [`truncate_with_spill`] / [`degrade_structured_output`]
//! - 文本安全读取的失败文案与落盘目录判定：[`text_file_problem`] /
//!   [`parse_memory_scope`] / [`is_inside_tool_output`]
//! - 动态工具注册表：[`DynamicToolRegistry`] 及其 register / unregister / promote /
//!   deferred / list / version / has / requiresApproval / contract / parallelSafe，
//!   外加 [`clip_description`] / [`rewrite_property_descriptions`] /
//!   [`rewrite_definition_descriptions`] / [`fit_dynamic_definition`]
//! - `tool_search`：[`search_dynamic_tools`]
//! - 分发骨架：[`execute_tool`] / [`execute_dynamic_tool`]（宿主级超时 + AbortSignal）
//!
//! 刻意没有移植的：内置工具的具体 case（`list_dir` / `read_file` / `run_command` / …）
//! —— 它们在各自的工具 crate 里，通过 [`BuiltinTools`] 注入分发骨架。
//!
//! 已知偏差：
//! - `isInsideToolOutput` 的「canonical 兜底分支」（工作区是 8.3 短路径 / junction 时）
//!   已按 Node 实现，但契约只录了词法分支：造 junction 在 Windows 上要特权、跨平台不稳定。
//! - 描述裁剪按 UTF-16 码元切片，surrogate pair 被劈开时 Rust 只能落成 U+FFFD，
//!   Node 会保留孤立代理并由 `JSON.stringify` 输出 `\udXXX`（`meow-context::js` 已记同一条）。

pub mod exec;
pub mod jsutil;
pub mod registry;
pub mod search;
pub mod shape;
pub mod text_file;
pub mod tool_result;

pub use exec::{
    AbortReason, AbortSignal, BuiltinFuture, BuiltinTools, NoBuiltinTools, Thrown, ToolRunOptions,
    execute_dynamic_tool, execute_tool,
};
pub use registry::{
    ADMIT_TOOL_NAME, ALWAYS_VISIBLE_DYNAMIC_TOOLS, BUILTIN_TOOL_NAMES, DYNAMIC_DESCRIPTION_LEVELS,
    DYNAMIC_TOOL_MAX_TOKENS, DynamicContract, DynamicExecutor, DynamicFuture, DynamicTool,
    DynamicToolRegistry, PINNED_DYNAMIC_TOOL_MAX, RETIRED_NAME_CAP, RegisterOutcome,
    clip_description, fit_dynamic_definition, rewrite_definition_descriptions,
    rewrite_property_descriptions,
};
pub use search::search_dynamic_tools;
pub use shape::{
    MAX_COMMAND_TOKENS, MAX_OUTPUT_TOKENS, MiddleTruncated, STRUCTURED_OUTPUT_TOKENS, SpillResult,
    Truncated, degrade_structured_output, tool_result, truncate_middle, truncate_output,
    truncate_with_spill,
};
pub use text_file::{
    MemoryScope, canonical_path_sync, is_inside_tool_output, parse_memory_scope, text_file_problem,
};
pub use tool_result::ToolResult;
