//! 输出预算（↔ `src/agent/output-budget.ts`）——**再导出，不实现**。
//!
//! 迁移前先查过 `meow-context`：`budget` 模块已经把 `resolveOutputBudget` 与
//! `clampOutputTokens` 逐字节对齐（含 `??` 的 nullish 语义、`Math.floor`、
//! `Infinity → null` 的序列化、`overflow` 分支），并已被 `context` 的契约用例锁住。
//! 同一个算式存在两份实现，唯一的结局是某天只改了一边、两边对同一份窗口给出不同的
//! `max_tokens` —— 那会直接变成 400 或者被服务商静默截断输入。
//!
//! 所以这里只做再导出，让 `meow-loop` 的使用方不必同时记住两个 crate 的路径；
//! 真正的契约校验在 `tests/contract.rs` 里对着 Node 的 `dist/agent/output-budget.js`
//! 录制值跑（重叠面就是「同一输入两边必须同输出」）。

pub use meow_context::budget::{
    BudgetSource, CONTEXT_SAFETY_TOKENS, DEFAULT_MAX_OUTPUT_TOKENS, MIN_OUTPUT_TOKENS,
    OutputBudget, clamp_output_tokens, resolve_output_budget,
};
