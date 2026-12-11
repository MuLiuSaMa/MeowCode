//! 工作流治理运行时（Rust 侧纯逻辑层）。
//!
//! 逐字对齐 `src/agent/workflow-runtime.ts`：tier 准入（T0 / T1 / T2）、lane 依赖推进、
//! 门禁序列与角色绑定、失败回跳（`loop-to`）/ 阻塞、修复次数上限、状态/快照/前沿报告。
//! 纯内存、无 IO——落盘（`.meowcode/harness.json`）、事件广播与回合循环/工具执行接线都在上层。
//!
//! 架构图文档的校验与三档内置种子复用 [`meow_store::harness_document`]（同一份 Node 导出
//! fixtures），本 crate 只做「文档 → 门禁序列」的推导与状态机。
//!
//! ```
//! use meow_workflow::{WorkflowOptions, WorkflowRuntime};
//! use serde_json::json;
//!
//! let mut workflow = WorkflowRuntime::new(WorkflowOptions::default());
//! let admitted = workflow.admit(&json!({"tier": "T1", "task_shape": "add feature X"}));
//! assert!(admitted.is_ok());
//! assert!(workflow.active());
//! assert!(workflow.frontier().unwrap().contains("await G4"));
//! ```

mod child;
mod harness;
mod run;
mod runtime;
mod text;

pub use child::{
    ChildCommand, ChildFinding, ChildResult, ChildStatus, ChildVerdict, GateVerdict, Severity,
};
pub use harness::{GateOnFail, HarnessGateStep, HarnessRoleOverride, WorkflowTier};
pub use run::{GateSlot, GateStatus, Lane, LaneStatus, Snapshot, SnapshotLane, WorkflowRun};
pub use runtime::{
    AdmitOutcome, ChildGateInput, DEFAULT_MAX_REPAIRS, GOVERNANCE_GATED_TOOLS, GateOutcome,
    MAIN_LANE_ID, WorkflowOptions, WorkflowRuntime,
};

/// 与 Node 字符串语义对齐的小工具（截断 / `clip` / `samePath`）。
pub mod text_js {
    pub use crate::text::{clip, same_path, truncate_utf16};
}
