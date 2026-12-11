//! 读文件切片与 diff 渲染（对齐 `src/agent/read-slice.ts`、`src/agent/diff.ts` 的纯逻辑部分）。
//!
//! 这两块的输出都会直接进模型请求或审批面板：切片的行号前缀与续读提示决定模型会不会再读一遍，
//! diff 的增删行数决定「已编辑 N 个文件」的口径，所以格式与数字都要逐字对齐。
//! 依赖文件读写的 `preview*Diff` 不在本 crate（要 edit-content / patch / paths）。

pub mod diff;
pub mod read_slice;

pub use diff::{DiffStats, count_diff_stats, render_change_snippet, render_diff};
pub use read_slice::{SliceOptions, SliceResult, slice_lines_for_model};
