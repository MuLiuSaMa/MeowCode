//! 审批规则匹配与命令风险判定。
//!
//! 逐字对齐三个 Node 源模块（Node 是唯一事实来源，改动不得改变语义、边界与文案）：
//! - [`rules`] ↔ `src/agent/approval-rules.ts`：`toRulePath` / `commandPrefix` / `matchApprovalRule`
//! - [`policy`] ↔ `src/agent/command-policy.ts`：`emptyCommandPolicy` / `parseCommandPolicy` / `matchCommandPolicy`
//! - [`risk`] ↔ `src/agent/command-risk.ts`：`isFileDeletionCommand` / `assessCommandRisk`
//!
//! 三个模块都是纯判定：不碰进程、不碰文件系统。落盘与缓存（`readApprovalRules` /
//! `addApprovalRule` / `loadCommandPolicy`）留给上层。
//!
//! 与 JS 语义对齐的两块底座：
//! - [`js_regex`]：把 JS 正则源码机械翻译成 `regex` crate 能编译的源码（`\s` 字符集、`\b`
//!   的 ASCII 语义、前瞻、ASCII 大小写折叠）。
//! - [`js_path`]：`node:path` 的 win32 / posix 子集，`toRulePath` 的平台分支靠它。

mod js_path;
mod js_regex;
mod policy;
mod risk;
mod rules;
mod shell_text;

pub use js_path::Platform;
pub use policy::{
    CommandPolicy, CommandPolicyAction, CommandPolicyDecision, CommandPolicyError,
    CommandPolicyMatch, CommandPolicyRule, empty_command_policy, match_command_policy,
    parse_command_policy,
};
pub use risk::{
    CommandRisk, CommandRiskCategory, CommandRiskLevel, assess_command_risk,
    is_file_deletion_command,
};
pub use rules::{
    ApprovalRule, ApprovalRuleMatch, ApprovalRuleMatchInput, ApprovalTarget, command_prefix,
    match_approval_rule, to_rule_path,
};

/// 与 `node:path` 对齐的路径工具（`to_rule_path` 的底座）。
pub mod path_js {
    pub use crate::js_path::{Platform, is_absolute, relative, resolve};
}
