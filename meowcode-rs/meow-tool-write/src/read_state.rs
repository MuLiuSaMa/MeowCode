//! 兼容层：读状态表已经搬到 `meow-tool-read`（[`meow_tool_read::read_state`]）。
//!
//! 表只有一张——只读工具的 `read_file` 与写工具的 `edit_file` 用的是同一个
//! [`meow_tool_read::read_state::shared()`] 实例（Node 的模块级 `states` Map）。
//! 这里只做转出，写类工具继续用 `crate::read_state::changed_since_read` 这类路径。
//!
//! 说明：这个 crate 曾经的独立 `states` 表已删除。两张表并存时，`ReadOnlyRunner`
//! 的 `read_file` 登记不到写工具查的那张，真实会话里的 stale 提示永远不触发。

pub use meow_tool_read::read_state::*;
