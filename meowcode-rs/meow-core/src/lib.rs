//! `meow-core`：回合编排（对齐 `src/agent/runtime.ts` + `src/agent/agent-loop.ts`）。
//!
//! 分工与 Node 的「薄循环 / 厚宿主」一致：
//! - [`turn`]：回合状态机（轮次迭代、流式请求、工具批调度、收尾），只依赖注入的宿主能力；
//! - [`events`]：事件构造（键序 = 真实 emit 点，见 `meow-events` 的 `EMIT_ORDER`）；
//! - [`session_log`]：回合内的会话落盘（checkpoint / turn_start / 消息 / usage / metrics / turn_end）；
//! - [`tools`]：工具分发与批调度（只读并发、写串行）。
//!
//! 宿主注入的东西（模型传输、工具执行、审批、时钟、事件出口）由调用方提供，所以
//! `meow-core` 本身不碰网络、不读环境变量、不猜配置。契约在
//! `fixtures/turn/`（`node scripts/rust-turn-contract.mjs record`）。

pub mod approval;
pub mod compaction_hook;
pub mod context_hook;
pub mod diagnostics;
pub mod escalation;
pub mod events;
pub mod governance;
pub mod guards;
pub mod plan_freshness;
pub mod resume;
pub mod sandbox_escape;
pub mod session_log;
pub mod stream;
pub mod task;
pub mod tool_digest;
pub mod tools;
pub mod tools_write;
pub mod turn;

pub use guards::{LoopGuard, TokenUsage, TurnBudget};
pub use session_log::{CheckpointOut, SessionLog, TurnStartInput};
pub use tools::{ToolBatchOutcome, ToolCallInput, ToolOutcome, ToolRunner};
pub use turn::{TurnHost, TurnOutcome, TurnPlan, run_turn};
