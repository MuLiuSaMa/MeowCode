//! 工具层共享基元（对齐 `src/agent/tool-output.ts`、`src/agent/tool-contract.ts`）。
//!
//! - [`output`]：超预算工具输出的落盘与 7 天清理（`run_code` 的沙箱日志也复用同一目录与保留策略）。
//! - [`contract`]：每工具契约（并发安全 / 只读 / 副作用 / 入参必填），并行判定与入参门禁的唯一声明处。

pub mod contract;
pub mod output;

pub use contract::{
    READ_MANY_MAX_PATHS, ToolArgsSpec, ToolContract, ToolSideEffects, builtin_tool_args,
    builtin_tool_contract, builtin_tool_contracts, is_parallel_safe_contract,
};
pub use output::{
    TOOL_OUTPUT_DIR, TOOL_OUTPUT_RETENTION_MS, persist_tool_output, persist_tool_output_bytes,
    sweep_tool_output,
};
