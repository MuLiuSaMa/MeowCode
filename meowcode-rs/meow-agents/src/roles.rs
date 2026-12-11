//! 内置角色注册表（对齐 `src/agent/agent-definition.ts`）。
//!
//! 角色是「编排产物」而非常驻对象——task 工具按角色实例化一个递归子 runtime，
//! 换的只是系统提示词与工具白名单。新增角色在此登记即可被 task 工具引用。

use std::borrow::Cow;
use std::sync::LazyLock;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::inheritance::{InheritedMember, inherited_member};
use crate::prompts;

/// 有序工具集合：Node 的 `ReadonlySet` 遍历序 = 插入序，契约按序比对，
/// 所以这里用 `Vec` 而不是 `HashSet`/`BTreeSet`（后者会按字典序重排）。
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ToolSet(Vec<Cow<'static, str>>);

impl ToolSet {
    /// 从静态切片构造（注册表用，零拷贝借用）。
    pub fn from_static(tools: &'static [&'static str]) -> Self {
        Self(tools.iter().map(|tool| Cow::Borrowed(*tool)).collect())
    }

    /// 从拥有所有权的名字构造（运行时拼出来的集合）。
    pub fn from_owned(tools: Vec<Cow<'static, str>>) -> Self {
        Self(tools)
    }

    /// 插入序遍历。
    pub fn iter(&self) -> impl Iterator<Item = &str> {
        self.0.iter().map(|tool| tool.as_ref())
    }

    /// 元素个数。
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// 是否为空集合（`new Set()`）。
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// `Set.prototype.has`。
    pub fn contains(&self, tool: &str) -> bool {
        self.0.iter().any(|candidate| candidate.as_ref() == tool)
    }

    /// 底层切片（保持插入序）。
    pub fn as_slice(&self) -> &[Cow<'static, str>] {
        &self.0
    }

    /// `[...set].sort()`：Node 的默认排序按 UTF-16 码元比较，这里照抄而不是用 `Ord`（字节序），
    /// 免得将来工具名里出现非 ASCII 字符时两边顺序分叉。
    pub fn sorted(&self) -> Vec<&str> {
        let mut tools: Vec<&str> = self.iter().collect();
        tools.sort_by(|left, right| left.encode_utf16().cmp(right.encode_utf16()));
        tools
    }
}

impl<'a> IntoIterator for &'a ToolSet {
    type Item = &'a str;
    type IntoIter = Box<dyn Iterator<Item = &'a str> + 'a>;

    fn into_iter(self) -> Self::IntoIter {
        Box::new(self.iter())
    }
}

/// 内置角色（`AgentRole`）：13 个，与注册表的键一一对应。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AgentRole {
    General,
    Explore,
    Planner,
    Scoper,
    DepthProber,
    Implementer,
    Reviewer,
    Verifier,
    FreshVerifier,
    Juror,
    Sweeper,
    GoalChecker,
    Custom,
}

impl AgentRole {
    /// 注册表键名（= `AgentRole` 的字面量）。
    pub fn as_str(self) -> &'static str {
        match self {
            AgentRole::General => "general",
            AgentRole::Explore => "explore",
            AgentRole::Planner => "planner",
            AgentRole::Scoper => "scoper",
            AgentRole::DepthProber => "depth-prober",
            AgentRole::Implementer => "implementer",
            AgentRole::Reviewer => "reviewer",
            AgentRole::Verifier => "verifier",
            AgentRole::FreshVerifier => "fresh-verifier",
            AgentRole::Juror => "juror",
            AgentRole::Sweeper => "sweeper",
            AgentRole::GoalChecker => "goal-checker",
            AgentRole::Custom => "custom",
        }
    }

    /// 只认注册表**自有**键；原型链继承键（`toString` 等）返回 `None`，交给调用方区分。
    pub fn parse(name: &str) -> Option<AgentRole> {
        AGENT_ROLE_NAMES
            .iter()
            .copied()
            .find(|role| role.as_str() == name)
    }
}

/// `AGENT_ROLE_NAMES`：task 工具 `agent_type` 枚举（顺序即文档顺序）。
pub const AGENT_ROLE_NAMES: [AgentRole; 13] = [
    AgentRole::General,
    AgentRole::Explore,
    AgentRole::Planner,
    AgentRole::Scoper,
    AgentRole::DepthProber,
    AgentRole::Implementer,
    AgentRole::Reviewer,
    AgentRole::Verifier,
    AgentRole::FreshVerifier,
    AgentRole::Juror,
    AgentRole::Sweeper,
    AgentRole::GoalChecker,
    AgentRole::Custom,
];

/// `DEFAULT_AGENT_TYPES`：基准 agent_type 枚举（= 标准档可派发的角色）。
/// tools.ts 的静态 schema 用它，其他档位由 runtime 的 `withSubagentRoles()` 在请求时替换。
pub const DEFAULT_AGENT_TYPES: [AgentRole; 7] = [
    AgentRole::General,
    AgentRole::Explore,
    AgentRole::Planner,
    AgentRole::Implementer,
    AgentRole::Reviewer,
    AgentRole::Verifier,
    AgentRole::Custom,
];

/// `AGENT_ROLE_LABELS`：角色的中文名（架构图节点名 / 左栏列表 / 徽章统一用它）。
pub const AGENT_ROLE_LABELS: [(AgentRole, &str); 13] = [
    (AgentRole::General, "通用"),
    (AgentRole::Explore, "探索"),
    (AgentRole::Planner, "规划"),
    (AgentRole::Scoper, "范围界定"),
    (AgentRole::DepthProber, "深挖"),
    (AgentRole::Implementer, "实现"),
    (AgentRole::Reviewer, "评审"),
    (AgentRole::Verifier, "验证"),
    (AgentRole::FreshVerifier, "独立复验"),
    (AgentRole::Juror, "终审"),
    (AgentRole::Sweeper, "收敛清扫"),
    (AgentRole::GoalChecker, "目标核对"),
    (AgentRole::Custom, "自定义"),
];

/// `AGENT_ROLE_HINTS`：角色的一句话说明（拼进 task 工具描述，让模型认得每个角色）。
pub const AGENT_ROLE_HINTS: [(AgentRole, &str); 13] = [
    (AgentRole::General, "all tools"),
    (AgentRole::Explore, "read-only search"),
    (AgentRole::Planner, "plan"),
    (AgentRole::Scoper, "fix scope"),
    (AgentRole::DepthProber, "prove assumptions"),
    (AgentRole::Implementer, "write+verify"),
    (AgentRole::Reviewer, "findings"),
    (AgentRole::Verifier, "run checks"),
    (AgentRole::FreshVerifier, "independent re-check"),
    (AgentRole::Juror, "PASS/FAIL sign-off"),
    (AgentRole::Sweeper, "convergence audit"),
    (AgentRole::GoalChecker, "check every ask"),
    (AgentRole::Custom, "graph-defined"),
];

/// `AgentDefinition`：一个内置角色的定义。
///
/// 字段顺序 = Node 对象字面量的键序（`name` / `description` / `systemPrompt` / `tools` /
/// `readOnly` / `writeDenied` / `expectedGates` / `injectInstructions`），序列化结果才能与
/// 录制逐字节对上。可选字段为 `None` 时整个键不出现（Node 里是 `undefined`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentDefinition {
    #[serde(default)]
    pub name: Cow<'static, str>,
    #[serde(default)]
    pub description: Cow<'static, str>,
    /// 子 runtime 的系统提示词。
    #[serde(default)]
    pub system_prompt: Cow<'static, str>,
    /// 工具白名单；`None` = 不限制（general 沿用父级全量工具，含 MCP / 浏览器动态工具）。
    /// 白名单不含 task：子 Agent 禁止嵌套派发。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<ToolSet>,
    /// 无文件写权限的角色（verifier 可跑命令但不可改文件）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_only: Option<bool>,
    /// 可以跑命令、但禁止任何文件写入的角色（verifier / fresh-verifier）。
    /// 与 read_only 的区别：read_only 会连 run_command 一起拦掉，验证角色必须能跑检查。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub write_denied: Option<bool>,
    /// 该角色有权关闭的治理门禁（门禁 id 由架构图定义，如 G4 / G6 / G7 / goal-check）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_gates: Option<Vec<Cow<'static, str>>>,
    /// `Some(false)` = 不注入工作区 AGENTS.md（explore 沿用旧行为）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inject_instructions: Option<bool>,
}

impl AgentDefinition {
    /// `definition.tools ? [...definition.tools].sort() : null`（/agent-definitions 载荷用）。
    pub fn sorted_tools(&self) -> Option<Vec<&str>> {
        self.tools.as_ref().map(ToolSet::sorted)
    }

    /// `definition.readOnly === true`。
    pub fn is_read_only(&self) -> bool {
        self.read_only == Some(true)
    }

    /// `definition.injectInstructions !== false`。
    pub fn injects_instructions(&self) -> bool {
        self.inject_instructions != Some(false)
    }

    /// `definition.expectedGates ?? []`。
    pub fn gates(&self) -> &[Cow<'static, str>] {
        self.expected_gates.as_deref().unwrap_or(&[])
    }
}

/// 静态注册表（只构建一次；`&'static` 借用，调用方零拷贝）。
struct RoleRegistry {
    agents: Vec<AgentDefinition>,
    explore_tools: ToolSet,
    verifier_tools: ToolSet,
    write_tools: ToolSet,
}

static REGISTRY: LazyLock<RoleRegistry> = LazyLock::new(RoleRegistry::build);

impl RoleRegistry {
    fn build() -> Self {
        let explore_tools = ToolSet::from_static(EXPLORE_TOOL_NAMES);
        let verifier_tools = ToolSet::from_static(VERIFIER_TOOL_NAMES);
        let write_tools = ToolSet::from_static(WRITE_TOOL_NAMES);

        // implementer 的白名单 = EXPLORE_TOOLS 展开后再追加写类工具（Node 里是
        // `new Set([...EXPLORE_TOOLS, ...])`，展开序即插入序）。
        let mut implementer_tools = explore_tools.clone();
        implementer_tools.0.extend(
            IMPLEMENTER_EXTRA_TOOL_NAMES
                .iter()
                .map(|tool| Cow::Borrowed(*tool)),
        );

        let gates = |gates: &'static [&'static str]| -> Option<Vec<Cow<'static, str>>> {
            Some(gates.iter().map(|gate| Cow::Borrowed(*gate)).collect())
        };

        let agents = vec![
            AgentDefinition {
                name: Cow::Borrowed("general"),
                description: Cow::Borrowed("全量工具，可改文件"),
                system_prompt: Cow::Borrowed(prompts::GENERAL_SYSTEM_PROMPT),
                tools: None,
                read_only: None,
                write_denied: None,
                expected_gates: None,
                inject_instructions: Some(true),
            },
            AgentDefinition {
                name: Cow::Borrowed("explore"),
                description: Cow::Borrowed("只读检索与探索，成本最低"),
                system_prompt: Cow::Borrowed(prompts::EXPLORE_SYSTEM_PROMPT),
                tools: Some(explore_tools.clone()),
                read_only: Some(true),
                write_denied: None,
                expected_gates: None,
                inject_instructions: Some(false),
            },
            AgentDefinition {
                name: Cow::Borrowed("planner"),
                description: Cow::Borrowed("只读规划：带文件路径的排序工作项"),
                system_prompt: Cow::Borrowed(prompts::PLANNER_SYSTEM_PROMPT),
                tools: Some(explore_tools.clone()),
                read_only: Some(true),
                write_denied: None,
                expected_gates: None,
                inject_instructions: Some(true),
            },
            AgentDefinition {
                name: Cow::Borrowed("scoper"),
                description: Cow::Borrowed("只读范围门禁：可改路径、不可碰契约、明确不做"),
                system_prompt: Cow::Borrowed(prompts::SCOPER_SYSTEM_PROMPT),
                tools: Some(explore_tools.clone()),
                read_only: Some(true),
                write_denied: None,
                expected_gates: gates(&["G2"]),
                inject_instructions: Some(true),
            },
            AgentDefinition {
                name: Cow::Borrowed("depth-prober"),
                description: Cow::Borrowed("只读深挖：逐条证实/证伪计划的假设（file:line）"),
                system_prompt: Cow::Borrowed(prompts::DEPTH_PROBER_SYSTEM_PROMPT),
                tools: Some(explore_tools.clone()),
                read_only: Some(true),
                write_denied: None,
                expected_gates: gates(&["G3.5"]),
                inject_instructions: Some(true),
            },
            AgentDefinition {
                name: Cow::Borrowed("implementer"),
                description: Cow::Borrowed("写代码：TDD 实现一个任务或 lane"),
                system_prompt: Cow::Borrowed(prompts::IMPLEMENTER_SYSTEM_PROMPT),
                tools: Some(implementer_tools),
                read_only: None,
                write_denied: None,
                expected_gates: gates(&["G4"]),
                inject_instructions: Some(true),
            },
            AgentDefinition {
                name: Cow::Borrowed("reviewer"),
                description: Cow::Borrowed("只读评审：severity + file:line 的编号 findings"),
                system_prompt: Cow::Borrowed(prompts::REVIEWER_SYSTEM_PROMPT),
                tools: Some(explore_tools.clone()),
                read_only: Some(true),
                write_denied: None,
                expected_gates: gates(&["G5"]),
                inject_instructions: Some(true),
            },
            AgentDefinition {
                name: Cow::Borrowed("verifier"),
                description: Cow::Borrowed("跑验证命令，报告退出码"),
                system_prompt: Cow::Borrowed(prompts::VERIFIER_SYSTEM_PROMPT),
                tools: Some(verifier_tools.clone()),
                read_only: None,
                // 不设 read_only：验证要真实执行命令（read-only 审批模式会拦 run_command），
                // 但必须 write_denied —— 否则 full 模式下验证角色能先把测试改绿再报 PASS。
                write_denied: Some(true),
                expected_gates: gates(&["G6"]),
                inject_instructions: Some(true),
            },
            AgentDefinition {
                name: Cow::Borrowed("fresh-verifier"),
                description: Cow::Borrowed("独立复验：没参与实现的人自己重跑检查（G6）"),
                system_prompt: Cow::Borrowed(prompts::FRESH_VERIFIER_SYSTEM_PROMPT),
                tools: Some(verifier_tools.clone()),
                read_only: None,
                write_denied: Some(true),
                expected_gates: gates(&["G6"]),
                inject_instructions: Some(true),
            },
            AgentDefinition {
                name: Cow::Borrowed("juror"),
                description: Cow::Borrowed(
                    "只读终审：只凭亲手打开的证据给 PASS/FAIL，默认 FAIL（G7）",
                ),
                system_prompt: Cow::Borrowed(prompts::JUROR_SYSTEM_PROMPT),
                tools: Some(explore_tools.clone()),
                read_only: Some(true),
                write_denied: None,
                expected_gates: gates(&["G7"]),
                inject_instructions: Some(true),
            },
            AgentDefinition {
                name: Cow::Borrowed("sweeper"),
                description: Cow::Borrowed("只读收敛清扫：调用方、兄弟模块、残留代码"),
                system_prompt: Cow::Borrowed(prompts::SWEEPER_SYSTEM_PROMPT),
                tools: Some(explore_tools.clone()),
                read_only: Some(true),
                write_denied: None,
                expected_gates: gates(&["sweep"]),
                inject_instructions: Some(true),
            },
            AgentDefinition {
                name: Cow::Borrowed("goal-checker"),
                description: Cow::Borrowed("只读目标核对：逐条对证据，默认未达成"),
                system_prompt: Cow::Borrowed(prompts::GOAL_CHECKER_SYSTEM_PROMPT),
                tools: Some(explore_tools.clone()),
                read_only: Some(true),
                write_denied: None,
                expected_gates: gates(&["goal-check"]),
                inject_instructions: Some(true),
            },
            AgentDefinition {
                name: Cow::Borrowed("custom"),
                description: Cow::Borrowed("自定义角色：提示词与工具在架构图节点里配置"),
                system_prompt: Cow::Borrowed(prompts::CUSTOM_SYSTEM_PROMPT),
                tools: None,
                read_only: None,
                write_denied: None,
                expected_gates: None,
                inject_instructions: Some(true),
            },
        ];

        Self {
            agents,
            explore_tools,
            verifier_tools,
            write_tools,
        }
    }
}

/// `EXPLORE_TOOLS` 的插入序名字。
const EXPLORE_TOOL_NAMES: &[&str] = &[
    "list_dir",
    "read_file",
    "read_many",
    "glob",
    "grep",
    "context_status",
    "diagnostics",
    "run_code",
    "web_search",
    "web_fetch",
    "git",
];

/// `VERIFIER_TOOLS` 的插入序名字。
const VERIFIER_TOOL_NAMES: &[&str] = &[
    "list_dir",
    "read_file",
    "read_many",
    "glob",
    "grep",
    "context_status",
    "diagnostics",
    "run_code",
    "run_command",
    "web_fetch",
    "web_search",
    "git",
];

/// implementer 在 `EXPLORE_TOOLS` 之后追加的工具（Node 里的展开顺序）。
const IMPLEMENTER_EXTRA_TOOL_NAMES: &[&str] = &[
    "write_file",
    "edit_file",
    "multi_edit",
    "delete_file",
    "move_file",
    "apply_patch",
    "run_command",
];

/// 写类工具：writeDenied 角色一律不可用。
///
/// `run_code` 不在此列 —— 它是只读批量的主力（批量读/搜索），写后门由 runCodeHostTool
/// 的桥接判定单独拦（见 AgentRuntime.denyHostWrites）。
const WRITE_TOOL_NAMES: &[&str] = &[
    "write_file",
    "edit_file",
    "multi_edit",
    "apply_patch",
    "delete_file",
    "move_file",
];

/// `BUILTIN_AGENTS`：顺序 = Node 对象字面量的键序。
pub fn builtin_agents() -> &'static [AgentDefinition] {
    &REGISTRY.agents
}

/// `EXPLORE_TOOLS`。
pub fn explore_tools() -> &'static ToolSet {
    &REGISTRY.explore_tools
}

/// `VERIFIER_TOOLS`。
pub fn verifier_tools() -> &'static ToolSet {
    &REGISTRY.verifier_tools
}

/// `WRITE_TOOLS`。
pub fn write_tools() -> &'static ToolSet {
    &REGISTRY.write_tools
}

/// `AGENT_ROLE_NAMES`。
pub fn agent_role_names() -> &'static [AgentRole] {
    &AGENT_ROLE_NAMES
}

/// `DEFAULT_AGENT_TYPES`。
pub fn default_agent_types() -> &'static [AgentRole] {
    &DEFAULT_AGENT_TYPES
}

/// `AGENT_ROLE_LABELS`（键序 = 注册表键序）。
pub fn agent_role_labels() -> &'static [(AgentRole, &'static str)] {
    &AGENT_ROLE_LABELS
}

/// `AGENT_ROLE_HINTS`（键序 = 注册表键序）。
pub fn agent_role_hints() -> &'static [(AgentRole, &'static str)] {
    &AGENT_ROLE_HINTS
}

/// `definitionFor(name)` 的返回值。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DefinitionLookup {
    /// 命中注册表自有键（未知键也走这里，回落 general）。
    Role {
        definition: &'static AgentDefinition,
        matched: bool,
    },
    /// 命中 `Object.prototype` 继承键：Node 的 `??` 不回落，直接把继承成员返回出去。
    Inherited(&'static InheritedMember),
}

impl DefinitionLookup {
    /// 拿角色定义；继承键没有定义，返回 `None`（调用方需要自己决定怎么办）。
    pub fn definition(&self) -> Option<&'static AgentDefinition> {
        match self {
            DefinitionLookup::Role { definition, .. } => Some(definition),
            DefinitionLookup::Inherited(_) => None,
        }
    }
}

/// `definitionFor`：未知角色（旧会话数据 / 模型幻觉）一律回落 general。
///
/// 例外是原型链继承键：`"toString" in BUILTIN_AGENTS` 为真且值不是 nullish，
/// Node 会把 `Object.prototype.toString` 原样返回（见 `inheritance` 模块）。
pub fn definition_for(name: &str) -> DefinitionLookup {
    if let Some(definition) = builtin_agents().iter().find(|agent| agent.name == name) {
        return DefinitionLookup::Role {
            definition,
            matched: true,
        };
    }
    if let Some(member) = inherited_member(name) {
        return DefinitionLookup::Inherited(member);
    }
    DefinitionLookup::Role {
        definition: builtin_agents()
            .iter()
            .find(|agent| agent.name == "general")
            .expect("the general role is always registered"),
        matched: false,
    }
}

/// `roleDeniesTool`：该角色是否禁止某个工具（写类工具 + writeDenied 角色）。
pub fn role_denies_tool(definition: &AgentDefinition, tool: &str) -> bool {
    definition.write_denied == Some(true) && write_tools().contains(tool)
}

/// `isAgentRole(name)`：字符串且 `name in BUILTIN_AGENTS`（含原型链继承键）。
pub fn is_agent_role(name: &Value) -> bool {
    name.as_str().is_some_and(is_agent_role_name)
}

/// `isAgentRole` 的字符串形态。
pub fn is_agent_role_name(name: &str) -> bool {
    AgentRole::parse(name).is_some() || inherited_member(name).is_some()
}
