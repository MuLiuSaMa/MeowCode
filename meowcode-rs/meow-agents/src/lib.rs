//! meow-agents：内置角色（`BUILTIN_AGENTS`）与主 Agent 档位（`AGENT_PROFILES`）注册表。
//!
//! 对齐 `src/agent/agent-definition.ts` 与 `src/agent/agent-profiles.ts`：角色定义、工具集合、
//! 中文标签、档位提示词与并行上限，以及 `GET /agent-definitions` 的载荷。
//!
//! # 契约
//!
//! - Node 导出（唯一事实来源）：`node scripts/rust-agents-contract.mjs record`
//!   → `meowcode-rs/fixtures/agents/agents-contract.json`（`JSON.stringify` 原样，无结尾换行）；
//! - Rust 侧：`tests/contract.rs` 逐字节 / 逐字段比对，失败时报首个差异位置与上下文；
//! - `node scripts/rust-agents-contract.mjs check` 只比 Node 与录制。
//!
//! # 形状上的三条约定
//!
//! - **集合是有序的**：Node 的 `ReadonlySet` 遍历序 = 插入序，契约按序比对，所以用
//!   [`ToolSet`]（`Vec`）而不是 `HashSet`/`BTreeSet`；
//! - **键序 = Node 对象字面量序**：结构体字段顺序即序列化键序，`Option::None` 的可选字段
//!   整键省略（Node 里是 `undefined`），档位的 `tools: null` 则保留 `null`；
//! - **提示词逐字节照抄**：`src/prompts.rs` 里的常量由 Node 源导出，长中文/英文文本一个标点
//!   都不能动——它们进每一条模型请求，漂移会让前缀缓存失效。
//!
//! # 平台变体
//!
//! 提示词按 `process.platform` 分支。这里落成可传参的函数（[`profiles::base_system_prompt_for`]
//! 等），无参版本固定为**录制平台 win32**（[`profiles::RECORDING_PLATFORM`]）。

mod inheritance;
mod node_json;
mod profiles;
mod prompts;
mod roles;
mod route;

pub mod child_result;

pub use child_result::{
    BuildChildResultInput, CHILD_RESULT_ROLES, ChildCommand, ChildFinding, ChildResult,
    ChildResultStatus, ChildSeverity, ChildVerdict, EVIDENCE_ROLES, HostObservations,
    build_child_result, is_child_result_role, is_evidence_role, merge_host_observations,
    normalize_child_result, render_child_result, validate_child_result,
};
pub use inheritance::{InheritedKind, InheritedMember, inherited_member, inherited_members};
pub use node_json::parse_json_like_node;
pub use profiles::{
    AGENT_PROFILE_IDS, AgentProfileDefinition, AgentProfileId, MAX_BACKGROUND_SUBAGENTS,
    MAX_SUBAGENTS_PER_TURN, ProfileLookup, RECORDING_PLATFORM, SubagentLimits, agent_profile_for,
    agent_profile_ids, agent_profiles, agent_profiles_for, base_system_prompt,
    base_system_prompt_for, complex_system_prompt, complex_system_prompt_for, default_shell_label,
    is_agent_profile, minimal_system_prompt, minimal_system_prompt_for, normalize_agent_profile,
    normalize_subagent_limits, platform_display_name, profile_allows_tool,
    profile_always_allowed_tools, read_subagent_limits_from_env,
    read_subagent_limits_from_process_env,
};
pub use roles::{
    AGENT_ROLE_HINTS, AGENT_ROLE_LABELS, AGENT_ROLE_NAMES, AgentDefinition, AgentRole,
    DEFAULT_AGENT_TYPES, DefinitionLookup, ToolSet, agent_role_hints, agent_role_labels,
    agent_role_names, builtin_agents, default_agent_types, definition_for, explore_tools,
    is_agent_role, is_agent_role_name, role_denies_tool, verifier_tools, write_tools,
};
pub use route::agent_definitions_payload;

/// `CHILD_RESULT_CONTRACT`：契约角色系统提示词末尾附加的结果契约文本
/// （来自 `src/agent/child-result.ts`，角色提示词里已经拼好，这里单独导出给子结果校验用）。
pub use prompts::CHILD_RESULT_CONTRACT;
