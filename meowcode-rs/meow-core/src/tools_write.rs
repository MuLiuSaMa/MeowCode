//! 写类工具执行器：把 [`ToolRunner`] 接到 `meow-tool-write` 上。
//!
//! 覆盖 `write_file` / `edit_file` / `multi_edit` / `delete_file` / `move_file` /
//! `apply_patch` 六个工具。编辑语义、io 错误文案、输出截断全部复用 `meow-tool-write`
//! （该 crate 已按 `fixtures/tool-write/` 的 Node 录制逐字节回放），这里只负责
//! runner 边界上的两件事：
//!
//! - 模型给的参数字符串 → `Value`：畸形 JSON 按空对象处理（与
//!   [`crate::tools::ReadOnlyRunner`] 同口径，等价于 Node 的 `(input ?? {})`）；
//! - `meow_tool_write::ToolResult` → [`ToolOutcome`]：写类工具只产出文本，
//!   `images` / `documents` 恒为空。
//!
//! 写类工具永远不进并发批：[`ToolRunner::is_parallel_safe`] 的默认实现只认只读集合，
//! 写工具名不在其中，所以这里不覆盖。

use std::path::PathBuf;

use serde_json::Value;

use crate::tools::{ToolCallInput, ToolOutcome, ToolRunner};

/// 写类工具的执行器。
///
/// ```
/// use meow_core::tools::{ToolCallInput, ToolRunner};
/// use meow_core::tools_write::WriteRunner;
///
/// let dir = std::env::temp_dir().join(format!("meow-write-runner-doc-{}", std::process::id()));
/// let _ = std::fs::remove_dir_all(&dir);
/// std::fs::create_dir_all(&dir).unwrap();
/// let runner = WriteRunner::new(&dir);
/// let call = ToolCallInput {
///     id: "call-1".to_owned(),
///     name: "write_file".to_owned(),
///     arguments: "{\"path\":\"a.txt\",\"content\":\"hi\\n\"}".to_owned(),
/// };
/// let outcome = runner.execute(&call);
/// assert!(outcome.ok);
/// assert_eq!(
///     outcome.output,
///     "Created a.txt (3 bytes)\nFile is up to date; no need to re-read."
/// );
/// std::fs::remove_dir_all(&dir).unwrap();
/// ```
pub struct WriteRunner {
    pub workspace: PathBuf,
    pub allow_outside_workspace: bool,
}

impl WriteRunner {
    pub fn new(workspace: impl Into<PathBuf>) -> Self {
        Self {
            workspace: workspace.into(),
            allow_outside_workspace: false,
        }
    }
}

impl ToolRunner for WriteRunner {
    fn execute(&self, call: &ToolCallInput) -> ToolOutcome {
        // 与 ReadOnlyRunner 同口径：畸形参数按空对象处理，让各工具再走自己的
        // 默认值 / 缺失字段文案（Node 的 `(input ?? {})`）。
        let input: Value = serde_json::from_str(&call.arguments)
            .unwrap_or_else(|_| Value::Object(serde_json::Map::new()));
        let result = meow_tool_write::execute_tool(
            &call.name,
            Some(&input),
            &self.workspace,
            meow_tool_write::ToolRunOptions {
                allow_outside_workspace: self.allow_outside_workspace,
            },
        );
        ToolOutcome::text(result.output, result.ok)
    }
}
