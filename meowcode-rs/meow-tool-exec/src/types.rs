//! `src/agent/exec/types.ts` 的常量。
//!
//! `ExecSpec` / `ExecResult` / `Unavailable` 不在这里重定义：它们与沙箱 runner 共用一份
//! 契约（`meow_sandbox::exec`），复制一份只会让两处漂移。

pub use meow_sandbox::exec::{ExecResult, ExecSpec, Unavailable};

/// 模型没给超时时用 120s（对齐 Claude Code 的默认值）。
pub const DEFAULT_COMMAND_TIMEOUT_MS: i64 = 120_000;
/// 模型能显式要求的上限：10 分钟。
pub const MAX_COMMAND_TIMEOUT_MS: i64 = 600_000;
/// 每路（stdout / stderr 各自）的采集上限，沿用现有 1MB 语义。
pub const MAX_COMMAND_OUTPUT_BYTES: usize = 1_000_000;
