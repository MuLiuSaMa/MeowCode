//! 主 Agent 档位注册表（会话级），对齐 `src/agent/agent-profiles.ts`。
//!
//! 一个档位决定根 runtime 的四件事——主提示词、可用工具白名单、可派发的子 Agent 角色白名单、
//! 并发子 Agent 上限。task / admit 是编排通道而非干活工具：任何档位都保留，只按档位收紧
//! task 的 agent_type 枚举。
//!
//! # 平台变体
//!
//! Node 侧 `baseSystemPromptFor(platform)` / `minimalSystemPromptFor(platform)` 的默认参数是
//! `process.platform`，模块级常量 `BASE_SYSTEM_PROMPT` / `MINIMAL_SYSTEM_PROMPT` /
//! `COMPLEX_SYSTEM_PROMPT` 以及 `AGENT_PROFILES.minimal.description` 都在模块加载时按宿主平台
//! 求值。这里把它们落成**可传参**的函数，并把**录制平台固定为 win32**（见
//! [`RECORDING_PLATFORM`]）：无参版本等价于 Node 在 win32 上的模块级常量。
//!
//! 极简档的 POSIX 分支还会调 `defaultShellLabel(platform)`。Node 的实现是：
//! `win32 → "PowerShell"`；`platform === process.platform → 解析 $SHELL`；否则
//! `darwin → "zsh"` / 其余 `"sh"`。录制平台是 win32，所以任何非 win32 的 platform 参数都落在
//! 最后一行；`$SHELL` 探测要等执行器批次迁移 `src/agent/exec/posix-shell.ts` 才能补上，
//! 在那之前 [`default_shell_label`] 表达的是「录制平台下的形状」。

use std::borrow::Cow;
use std::sync::LazyLock;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::inheritance::{InheritedMember, inherited_member};
use crate::node_json::parse_json_like_node;
use crate::prompts;
use crate::roles::{ToolSet, agent_role_names};

/// 录制平台：契约 fixtures 是在 win32 上录的，`defaultShellLabel` 的 `$SHELL` 探测分支因此
/// 永远不会被命中。
pub const RECORDING_PLATFORM: &str = "win32";

/// `platformDisplayName(platform)`：写进提示词的展示名；未知平台原样返回。
pub fn platform_display_name(platform: &str) -> &str {
    match platform {
        "win32" => "Windows",
        "darwin" => "macOS",
        "linux" => "Linux",
        other => other,
    }
}

/// `defaultShellLabel(platform)` 在录制平台（win32）下的等价物。
pub fn default_shell_label(platform: &str) -> &'static str {
    match platform {
        "win32" => "PowerShell",
        "darwin" => "zsh",
        _ => "sh",
    }
}

/// `baseSystemPromptFor(platform)`：标准档提示词。
pub fn base_system_prompt_for(platform: &str) -> String {
    prompts::BASE_PROMPT_TEMPLATE.replace("{platform}", platform_display_name(platform))
}

/// `minimalSystemPromptFor(platform)`：极简档提示词（两个干活工具，一切读写都走平台默认 shell）。
pub fn minimal_system_prompt_for(platform: &str) -> String {
    if platform == "win32" {
        return prompts::MINIMAL_WINDOWS_PROMPT.to_string();
    }
    prompts::MINIMAL_POSIX_PROMPT_TEMPLATE
        .replace("{os}", platform_display_name(platform))
        .replace("{shell}", default_shell_label(platform))
}

/// `COMPLEX_SYSTEM_PROMPT` 的平台化版本：标准提示词 + 编排要求（不改变权限与门禁，只改工作方式）。
pub fn complex_system_prompt_for(platform: &str) -> String {
    let mut prompt = base_system_prompt_for(platform);
    prompt.push_str(prompts::COMPLEX_PROMPT_SUFFIX);
    prompt
}

/// `BASE_SYSTEM_PROMPT`（录制平台 win32 上的模块级常量）。
pub fn base_system_prompt() -> String {
    base_system_prompt_for(RECORDING_PLATFORM)
}

/// `MINIMAL_SYSTEM_PROMPT`（录制平台 win32 上的模块级常量）。
pub fn minimal_system_prompt() -> String {
    minimal_system_prompt_for(RECORDING_PLATFORM)
}

/// `COMPLEX_SYSTEM_PROMPT`（录制平台 win32 上的模块级常量）。
pub fn complex_system_prompt() -> String {
    complex_system_prompt_for(RECORDING_PLATFORM)
}

/// `MAX_SUBAGENTS_PER_TURN`：标准档的并发默认值。
pub const MAX_SUBAGENTS_PER_TURN: u32 = 3;

/// `MAX_BACKGROUND_SUBAGENTS`：后台子 Agent 的并发上限（独立于每回合准入数）。
pub const MAX_BACKGROUND_SUBAGENTS: u32 = 4;

/// `AgentProfileId`：三个主 Agent 档位。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentProfileId {
    Standard,
    Minimal,
    Complex,
}

impl AgentProfileId {
    /// 全部档位，顺序 = `AGENT_PROFILE_IDS`。
    pub const ALL: [AgentProfileId; 3] = [
        AgentProfileId::Standard,
        AgentProfileId::Minimal,
        AgentProfileId::Complex,
    ];

    /// 档位 id 字符串。
    pub fn as_str(self) -> &'static str {
        match self {
            AgentProfileId::Standard => "standard",
            AgentProfileId::Minimal => "minimal",
            AgentProfileId::Complex => "complex",
        }
    }

    /// 解析档位 id；原型链继承键（`toString` 等）不算档位。
    pub fn parse(id: &str) -> Option<AgentProfileId> {
        AgentProfileId::ALL
            .iter()
            .copied()
            .find(|profile| profile.as_str() == id)
    }
}

/// `AGENT_PROFILE_IDS`。
pub const AGENT_PROFILE_IDS: [AgentProfileId; 3] = AgentProfileId::ALL;

/// `AgentProfileDefinition`：一个主 Agent 档位。
///
/// 字段顺序 = Node 对象字面量的键序。注意 `tools` 与角色定义不同：档位里是显式 `null`
/// （全量工具），所以序列化保留 `null` 而不是省略键。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentProfileDefinition {
    #[serde(default)]
    pub id: Cow<'static, str>,
    /// 展示名（Composer 胶囊 / 架构页菜单）。
    #[serde(default)]
    pub name: Cow<'static, str>,
    /// 一行说明（弹层副标题）。
    #[serde(default)]
    pub tagline: Cow<'static, str>,
    /// 详细说明（架构页详情）。
    #[serde(default)]
    pub description: Cow<'static, str>,
    /// 根 runtime 的主提示词。
    #[serde(default)]
    pub prompt: Cow<'static, str>,
    /// task 可派发的角色白名单；顺序即 agent_type 枚举顺序。
    #[serde(default)]
    pub roles: Vec<Cow<'static, str>>,
    /// 主 Agent 工具白名单；`None` = 全量（task / admit 始终放行）。
    #[serde(default)]
    pub tools: Option<ToolSet>,
    /// 单回合并发子 Agent 上限。
    #[serde(default)]
    pub max_subagents: u32,
    /// 子 Agent 嵌套深度上限（顶层 = 0；标准档允许再派一层）。
    #[serde(default)]
    pub max_subagent_depth: u32,
}

impl AgentProfileDefinition {
    /// `profile.tools ? [...profile.tools].sort() : null`（/agent-definitions 载荷用）。
    pub fn sorted_tools(&self) -> Option<Vec<&str>> {
        self.tools.as_ref().map(ToolSet::sorted)
    }
}

/// 标准档默认可派发的角色：通用 / Explore / 规划 + 三道门禁角色 + 自定义。
const STANDARD_ROLES: &[&str] = &[
    "general",
    "explore",
    "planner",
    "implementer",
    "reviewer",
    "verifier",
    "custom",
];

/// 极简档只留 general / explore。
const MINIMAL_ROLES: &[&str] = &["general", "explore"];

/// 极简档的工具白名单。
const MINIMAL_TOOL_NAMES: &[&str] = &["read_file", "run_command"];

/// 极简档说明里的 shell 片段随平台变（Node 用 `process.platform === "win32"` 三元表达式）。
const MINIMAL_DESCRIPTION_HEAD: &str = "极简主 Agent：只保留 read_file 与 run_command（";
const MINIMAL_DESCRIPTION_TAIL: &str = " 读写文件），子 Agent 仅 general / explore，单回合最多 1 个。省 token、链路短，但没有逐文件 diff 审阅。";

fn minimal_description(platform: &str) -> String {
    let shell = if platform == "win32" {
        "PowerShell"
    } else {
        "shell"
    };
    format!("{MINIMAL_DESCRIPTION_HEAD}{shell}{MINIMAL_DESCRIPTION_TAIL}")
}

fn role_names(roles: &'static [&'static str]) -> Vec<Cow<'static, str>> {
    roles.iter().map(|role| Cow::Borrowed(*role)).collect()
}

/// 按给定平台构建三档注册表（顺序 = `AGENT_PROFILE_IDS`）。
pub fn agent_profiles_for(platform: &str) -> Vec<AgentProfileDefinition> {
    vec![
        AgentProfileDefinition {
            id: Cow::Borrowed("standard"),
            name: Cow::Borrowed("标准 Agent"),
            tagline: Cow::Borrowed("完整能力：全量工具 + 全部子 Agent"),
            description: Cow::Borrowed(
                "MeowCode 的默认主 Agent：全量工具、全部子 Agent 角色按需派发，单回合最多 3 个子 Agent。",
            ),
            prompt: Cow::Owned(base_system_prompt_for(platform)),
            roles: role_names(STANDARD_ROLES),
            tools: None,
            max_subagents: MAX_SUBAGENTS_PER_TURN,
            max_subagent_depth: 2,
        },
        AgentProfileDefinition {
            id: Cow::Borrowed("minimal"),
            name: Cow::Borrowed("极简 Agent"),
            tagline: Cow::Borrowed("只有 read_file + run_command，自己动手"),
            description: Cow::Owned(minimal_description(platform)),
            prompt: Cow::Owned(minimal_system_prompt_for(platform)),
            roles: role_names(MINIMAL_ROLES),
            tools: Some(ToolSet::from_static(MINIMAL_TOOL_NAMES)),
            max_subagents: 1,
            max_subagent_depth: 1,
        },
        AgentProfileDefinition {
            id: Cow::Borrowed("complex"),
            name: Cow::Borrowed("复杂 Agent"),
            tagline: Cow::Borrowed("先规划，再并行实现，逐关评审验证"),
            description: Cow::Borrowed(
                "复杂主 Agent：全量工具 + 13 个子 Agent 角色（含范围界定 / 深挖 / 独立复验 / 终审 / 收敛清扫 / 目标核对），架构图跑 G0→G1→G2→G3.5→G4→G5→G6→G7→sweep→goal-check 十道门禁，单回合最多 5 个子 Agent。",
            ),
            prompt: Cow::Owned(complex_system_prompt_for(platform)),
            roles: agent_role_names()
                .iter()
                .map(|role| Cow::Borrowed(role.as_str()))
                .collect(),
            tools: None,
            max_subagents: 5,
            max_subagent_depth: 3,
        },
    ]
}

static PROFILES: LazyLock<Vec<AgentProfileDefinition>> =
    LazyLock::new(|| agent_profiles_for(RECORDING_PLATFORM));

/// `AGENT_PROFILES`：录制平台（win32）上的模块级注册表。
pub fn agent_profiles() -> &'static [AgentProfileDefinition] {
    &PROFILES
}

/// `AGENT_PROFILE_IDS`。
pub fn agent_profile_ids() -> &'static [AgentProfileId] {
    &AGENT_PROFILE_IDS
}

/// `isAgentProfile(value)`。
pub fn is_agent_profile(value: &Value) -> bool {
    value
        .as_str()
        .is_some_and(|id| AgentProfileId::parse(id).is_some())
}

/// `normalizeAgentProfile(value)`：未知档位（旧会话 / 旧客户端 / 模型幻觉）一律回落 standard。
pub fn normalize_agent_profile(value: &Value) -> AgentProfileId {
    value
        .as_str()
        .and_then(AgentProfileId::parse)
        .unwrap_or(AgentProfileId::Standard)
}

/// `agentProfileFor(id)` 的返回值。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProfileLookup {
    /// 命中注册表自有键（未知键也走这里，回落 standard）。
    Profile {
        profile: &'static AgentProfileDefinition,
        matched: bool,
    },
    /// 命中 `Object.prototype` 继承键：Node 的 `??` 不回落，直接把继承成员返回出去。
    Inherited(&'static InheritedMember),
}

impl ProfileLookup {
    /// 拿档位定义；继承键没有定义，返回 `None`。
    pub fn profile(&self) -> Option<&'static AgentProfileDefinition> {
        match self {
            ProfileLookup::Profile { profile, .. } => Some(profile),
            ProfileLookup::Inherited(_) => None,
        }
    }
}

/// `agentProfileFor(id)`：未知档位一律回落 standard（原型链继承键除外）。
pub fn agent_profile_for(id: &str) -> ProfileLookup {
    if let Some(profile) = agent_profiles().iter().find(|profile| profile.id == id) {
        return ProfileLookup::Profile {
            profile,
            matched: true,
        };
    }
    if let Some(member) = inherited_member(id) {
        return ProfileLookup::Inherited(member);
    }
    ProfileLookup::Profile {
        profile: agent_profiles()
            .iter()
            .find(|profile| profile.id == "standard")
            .expect("the standard profile is always registered"),
        matched: false,
    }
}

/// `PROFILE_ALWAYS_ALLOWED_TOOLS`：task / admit 是编排通道，档位收紧工具时不裁掉它们。
const ALWAYS_ALLOWED_TOOL_NAMES: &[&str] = &["task", "admit"];

static ALWAYS_ALLOWED_TOOLS: LazyLock<ToolSet> =
    LazyLock::new(|| ToolSet::from_static(ALWAYS_ALLOWED_TOOL_NAMES));

/// `PROFILE_ALWAYS_ALLOWED_TOOLS`。
pub fn profile_always_allowed_tools() -> &'static ToolSet {
    &ALWAYS_ALLOWED_TOOLS
}

/// `profileAllowsTool`：该档位是否允许某个工具（不含编排通道放行；调用方自行叠加）。
pub fn profile_allows_tool(profile: &AgentProfileDefinition, tool: &str) -> bool {
    match &profile.tools {
        None => true,
        Some(tools) => profile_always_allowed_tools().contains(tool) || tools.contains(tool),
    }
}

/// `SubagentLimits`：设置页可调的「每个主 Agent 并行数量」覆盖；缺省用档位内置值。
///
/// 键序 = `AGENT_PROFILE_IDS`；`None` 的档位不出现（Node 的 `Partial<Record<...>>`）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct SubagentLimits {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub standard: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub minimal: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub complex: Option<u8>,
}

impl SubagentLimits {
    /// 按档位 id 取覆盖值。
    pub fn get(&self, id: &str) -> Option<u8> {
        match AgentProfileId::parse(id)? {
            AgentProfileId::Standard => self.standard,
            AgentProfileId::Minimal => self.minimal,
            AgentProfileId::Complex => self.complex,
        }
    }
}

/// `normalizeSubagentLimits`：只保留三个档位的 1..10 整数。
///
/// 脏输入一律丢弃：非对象（含数组 / null / 数字 / 字符串 / 布尔）直接返回空；字段不是
/// 有限数字（字符串、null、布尔、对象、数组）不落键。`Math.floor` 之后再夹到 1..10，
/// 所以 `0` / `-5` 变 1、`11` / `1e21` 变 10、`3.9` 变 3。
pub fn normalize_subagent_limits(value: &Value) -> SubagentLimits {
    let Some(object) = value.as_object() else {
        return SubagentLimits::default();
    };
    let mut limits = SubagentLimits::default();
    for id in AGENT_PROFILE_IDS {
        let Some(raw) = object.get(id.as_str()).and_then(Value::as_f64) else {
            continue;
        };
        if !raw.is_finite() {
            continue;
        }
        let clamped = raw.floor().clamp(1.0, 10.0) as u8;
        match id {
            AgentProfileId::Standard => limits.standard = Some(clamped),
            AgentProfileId::Minimal => limits.minimal = Some(clamped),
            AgentProfileId::Complex => limits.complex = Some(clamped),
        }
    }
    limits
}

/// `readSubagentLimitsFromEnv`：env 给初值（桌面端把设置注入 server）；解析失败按未设置处理。
///
/// 参数是 `MEOWCODE_AGENT_LIMITS` 的原始值：`None` = 未设置（Node 的 `?? "{}"`），
/// 空串走 `JSON.parse("")` 抛错 → `{}`。真正的进程环境读取留给调用方
/// （`std::env::var("MEOWCODE_AGENT_LIMITS").ok()`），这样契约可以注入假 env。
pub fn read_subagent_limits_from_env(raw: Option<&str>) -> SubagentLimits {
    match parse_json_like_node(raw.unwrap_or("{}")) {
        Some(value) => normalize_subagent_limits(&value),
        None => SubagentLimits::default(),
    }
}

/// 读真实进程环境的便捷封装（等价于 Node 的 `readSubagentLimitsFromEnv()`）。
pub fn read_subagent_limits_from_process_env() -> SubagentLimits {
    read_subagent_limits_from_env(std::env::var("MEOWCODE_AGENT_LIMITS").ok().as_deref())
}
