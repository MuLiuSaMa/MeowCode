//! `task` 工具的生产装配：把 Node 端 `agent-profiles` / `agent-definition` /
//! 当前激活 provider 的语义落成 [`TaskRuntime`]，并给出 `task` 工具定义的三段动态改写。
//!
//! 事实来源（逐项对齐，行号见 handoff）：
//!
//! - 档位与并发上限：`src/agent/agent-profiles.ts` 的 `AGENT_PROFILES` /
//!   `normalizeSubagentLimits`，以及 `src/agent/runtime.ts` 的 `effectiveSubagentLimit()`
//!   （设置覆盖优先，否则档位内置值）；
//! - 角色：`src/agent/agent-definition.ts` 的 `BUILTIN_AGENTS` + `runtime.ts` 的
//!   `createSubagentRuntime`（提示词 / 工具白名单 / `readOnly → read-only` 审批模式）；
//! - `task` 工具定义：`runtime.ts` 的 `withSubagentProviderHint` / `withSubagentBudgetHint` /
//!   `withSubagentRoles` 三段改写（provider 提示 → 并发提示 → 档位角色枚举）；
//! - 子会话目录：`runtime.ts` 的 `beginSubagent` ——
//!   `<sessionsDir>/subagents/<parentSessionId>/<agentId>.jsonl`。
//!
//! # 已知偏差
//!
//! - 角色工具表只发 [`HostToolRunner`](crate::turn_host::HostToolRunner) 能执行的
//!   [`tool_catalog`](crate::routes_prompt::tool_catalog)：Node 的 explore / verifier
//!   白名单还含 `run_code` / `diagnostics`，Rust 侧没有对应执行器，发出去只会得到
//!   `Unknown tool`；
//! - 子会话只有一个 system 消息（core 的 `SubagentRoleConfig.system_prompt`），不追加
//!   工作区 instructions / 增量段；Node 的子 runtime 会走完整装配；
//! - 架构图的角色覆盖（`workflow.roleOverride`）未接，角色一律取内置注册表；
//! - `task` 入参里的 `provider` / `reasoning_effort` 由 core 解析进 `TaskDispatch`，但
//!   还没有用于选择角色 provider；`/review/start` 按 Node 的 `reviewChanges` 单独把
//!   reviewer 的 provider 指向辅助模型（配置了且可用时）。
//!
//! 生产调用点（主线程接线，见 handoff）：
//! - `routes_prompt::run_job`：`production(...)` → `with_task_runtime`，模型工具目录改用
//!   [`tool_catalog_with_task`]；
//! - `routes_review::review_start`：`production_for_review(...)` 后派发一次 `task` 调用。

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use meow_agents::{
    AgentDefinition, AgentProfileDefinition, agent_profile_for, agent_role_hints, definition_for,
    role_denies_tool,
};
use meow_core::task::SUBAGENT_BUDGET_PER_TURN;
use meow_core::turn::{SubagentRoleConfig, TaskConfig};
use meow_session::SessionStore;
use meow_session::json::{JsString, JsValue};
use serde_json::Value;

use crate::routes_session_extra::{last_setting, normalize_approval_mode};
use crate::runtime_settings::RuntimeSettings;
use crate::turn_host::TaskRuntime;

/// 一个档位在当前进程里生效的静态配置（`activeProfile` + `effectiveSubagentLimit()`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileRuntime {
    pub id: String,
    /// `activeProfile.name`：拒绝文案里用（如「标准 Agent」）。
    pub name: String,
    /// `effectiveSubagentLimit()`：设置覆盖优先，否则档位内置值。
    pub max_foreground: u32,
    /// 嵌套深度上限（根 = 0）。
    pub max_depth: u32,
    /// 档位允许派发的角色（顺序即 task 的 agent_type 枚举）。
    pub allowed_roles: Vec<String>,
    /// 档位工具白名单；`None` = 全量（task / admit 始终放行）。
    pub tools: Option<Vec<String>>,
}

/// 当前会话的档位配置（`lastSetting(store, "agentProfile")`，缺省 / 非法值回落 standard）。
pub fn profile_runtime(store: &SessionStore) -> ProfileRuntime {
    let id = last_setting(store.entries(), "agentProfile")
        .and_then(|value| value.as_string().map(JsString::to_string_lossy))
        .unwrap_or_else(|| "standard".to_owned());
    let profile = agent_profile_for(&id)
        .profile()
        .unwrap_or_else(|| fallback_profile());
    let limit = RuntimeSettings::shared().subagent_limit_for(&profile.id);
    profile_runtime_for(profile, limit)
}

fn fallback_profile() -> &'static AgentProfileDefinition {
    agent_profile_for("standard")
        .profile()
        .expect("the standard profile is always registered")
}

fn profile_runtime_for(
    profile: &AgentProfileDefinition,
    limit_override: Option<u8>,
) -> ProfileRuntime {
    ProfileRuntime {
        id: profile.id.to_string(),
        name: profile.name.to_string(),
        max_foreground: limit_override
            .map(u32::from)
            .unwrap_or(profile.max_subagents),
        max_depth: profile.max_subagent_depth,
        allowed_roles: profile.roles.iter().map(|role| role.to_string()).collect(),
        tools: profile
            .tools
            .as_ref()
            .map(|tools| tools.iter().map(str::to_owned).collect()),
    }
}

/// 根 runtime 的 `task` 装配（`routes_prompt` 的回合宿主）。
///
/// `provider` 是当前激活项（`provider_registry::active_provider()`）；角色 provider
/// 一律跟随它（core 尚未按 `task` 入参选择 provider）。
pub fn production(store: &SessionStore, sessions_dir: &Path, provider: Value) -> TaskRuntime {
    build(store, sessions_dir, provider.clone(), provider)
}

/// `/review/start` 的装配：reviewer 角色按 `runtime.reviewChanges` 的规则优先走辅助模型
/// （`auxProvider()` 命中且启用时），其余角色仍跟随当前激活项。
pub fn production_for_review(
    store: &SessionStore,
    sessions_dir: &Path,
    provider: Value,
) -> TaskRuntime {
    let providers = crate::provider_registry::providers();
    let aux = RuntimeSettings::shared().aux_provider();
    let reviewer = resolve_provider(&providers, &provider, aux.as_deref());
    build(store, sessions_dir, provider, reviewer)
}

fn build(
    store: &SessionStore,
    sessions_dir: &Path,
    root_provider: Value,
    reviewer_provider: Value,
) -> TaskRuntime {
    let profile = profile_runtime(store);
    let session_id = store.id().unwrap_or_default();
    let approval_mode = parent_approval_mode(store);
    let config = TaskConfig {
        profile_name: profile.name.clone(),
        max_foreground: profile.max_foreground,
        budget: SUBAGENT_BUDGET_PER_TURN,
        max_depth: profile.max_depth,
        depth: 0,
        sessions_dir: sessions_dir.to_string_lossy().into_owned(),
        trace_id: trace_id(store, &session_id),
        allowed_roles: profile.allowed_roles.clone(),
        plan_steps: plan_steps(store.entries()),
    };
    // 架构图角色节点的提示词 / 工具白名单覆盖（Node `createSubagentRuntime` 的 `workflow.roleOverride`）。
    let overrides = role_overrides(store);
    let mut roles = Vec::new();
    for role in profile.allowed_roles.iter() {
        let Some(definition) = definition_for(role).definition() else {
            continue;
        };
        let provider = if role == "reviewer" {
            &reviewer_provider
        } else {
            &root_provider
        };
        // 每个角色按自己服务商的能力裁剪工具目录（根 / reviewer / 其他角色可能不同模型）。
        let catalog = crate::routes_prompt::tool_catalog_for(Some(provider));
        roles.push((
            role.clone(),
            role_config(
                definition,
                provider,
                &profile,
                &approval_mode,
                &catalog,
                &config,
                overrides.get(role),
            ),
        ));
    }
    let mut runtime = TaskRuntime::new(config, roles);
    runtime.profile_tools = profile.tools.clone();
    runtime.root_provider = Some(root_provider);
    runtime
}

/// `createSubagentRuntime` 的静态输入：角色提示词、工具白名单、provider 与审批模式。
/// 架构图角色覆盖（`HarnessRoleOverride` 的局部镜像：只取提示词与工具白名单）。
#[derive(Clone, Debug, Default)]
struct RoleOverride {
    system_prompt: Option<String>,
    tools: Option<Vec<String>>,
}

fn session_cwd(store: &SessionStore) -> PathBuf {
    store
        .entries()
        .first()
        .and_then(|header| header.get("cwd"))
        .and_then(JsValue::as_string)
        .map(JsString::to_string_lossy)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// 当前生效的架构图 id：`harnessArchitecture || agentProfile`（与 `routes_prompt` 同口径）。
fn harness_architecture_id(store: &SessionStore) -> String {
    if let Some(architecture) = last_setting(store.entries(), "harnessArchitecture")
        .and_then(|value| value.as_string().map(JsString::to_string_lossy))
        .filter(|value| !value.is_empty())
    {
        return architecture;
    }
    match last_setting(store.entries(), "agentProfile")
        .and_then(|value| value.as_string().map(JsString::to_string_lossy))
        .as_deref()
    {
        Some(profile @ ("standard" | "minimal" | "complex")) => profile.to_owned(),
        _ => "standard".to_owned(),
    }
}

/// `workflow.roleOverride(role)`：架构图里 `type="role"` 节点的 `systemPrompt` / `tools` 覆盖。
fn role_overrides(store: &SessionStore) -> HashMap<String, RoleOverride> {
    let document = meow_store::harness_document::load_document(
        &session_cwd(store),
        &harness_architecture_id(store),
    );
    derive_role_overrides(&document)
}

/// `deriveRoleOverrides`：按节点顺序收集，同角色类型后者整体覆盖（不是合并）。
fn derive_role_overrides(document: &Value) -> HashMap<String, RoleOverride> {
    let mut overrides = HashMap::new();
    let Some(nodes) = document.get("nodes").and_then(Value::as_array) else {
        return overrides;
    };
    for node in nodes {
        if node.get("type").and_then(Value::as_str) != Some("role") {
            continue;
        }
        let Some(data) = node.get("data") else {
            continue;
        };
        let system_prompt = data
            .get("systemPrompt")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let tools = data.get("tools").and_then(Value::as_array).map(|tools| {
            tools
                .iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect::<Vec<_>>()
        });
        if system_prompt.is_none() && tools.is_none() {
            continue;
        }
        let role = match data.get("role") {
            Some(Value::String(role)) => Some(role.as_str()),
            _ => node.get("id").and_then(Value::as_str),
        };
        if let Some(role) = role {
            overrides.insert(
                role.to_owned(),
                RoleOverride {
                    system_prompt,
                    tools,
                },
            );
        }
    }
    overrides
}

#[allow(clippy::too_many_arguments)]
fn role_config(
    definition: &AgentDefinition,
    provider: &Value,
    profile: &ProfileRuntime,
    parent_approval_mode: &str,
    catalog: &[Value],
    config: &TaskConfig,
    override_role: Option<&RoleOverride>,
) -> SubagentRoleConfig {
    let override_tools = override_role.and_then(|item| item.tools.as_deref());
    let override_prompt = override_role
        .and_then(|item| item.system_prompt.as_deref())
        .map(str::trim)
        .filter(|prompt| !prompt.is_empty());
    let mut tools: Vec<Value> = catalog
        .iter()
        .filter(|tool| {
            let name = tool_name(tool);
            // 覆盖白名单就是角色白名单（Node 用 `new Set(override.tools.filter(t => t !== "task"))`），
            // 但 writeDenied 角色连覆盖也不能放开写类工具。
            let role_allows = match override_tools {
                Some(tools) => tools.iter().any(|tool| tool == name) && name != "task",
                None => definition
                    .tools
                    .as_ref()
                    .is_none_or(|allowed| allowed.contains(name)),
            };
            let profile_allows = profile.tools.as_ref().is_none_or(|allowed| {
                allowed.iter().any(|tool| tool == name) || name == "task" || name == "admit"
            });
            role_allows && profile_allows && !role_denies_tool(definition, name)
        })
        .cloned()
        .collect();
    // general / custom 没有工具白名单：动态工具（MCP / 插件注册的工具）与嵌套 task
    // 都挂上；schema 里对 general 的承诺是 "full tools"。架构图覆盖了角色工具表时不放开。
    if override_tools.is_none() && definition.tools.is_none() && profile.tools.is_none() {
        tools.extend(crate::routes_prompt::plugin_tool_definitions());
        if child_can_dispatch(config) {
            insert_task_definition(&mut tools, task_tool_definition_from(config));
        }
    }
    let system_prompt = match override_prompt {
        Some(prompt) => format!("{}\n\n{prompt}", definition.system_prompt),
        None => definition.system_prompt.to_string(),
    };
    SubagentRoleConfig {
        provider: provider.clone(),
        system_prompt,
        tools,
        // `runtime.ts`：`definitionFor(agentType).readOnly ? "read-only" : approvalMode`
        approval_mode: if definition.is_read_only() {
            "read-only".to_owned()
        } else {
            parent_approval_mode.to_owned()
        },
        // 验证角色：能跑命令但禁止 run_code 的宿主写桥（Node `denyHostWrites`）。
        deny_host_writes: definition.write_denied == Some(true),
    }
}

fn child_can_dispatch(config: &TaskConfig) -> bool {
    let child_depth = config.depth.saturating_add(1);
    child_depth < config.max_depth && config.budget.saturating_sub(1) > 0
}

/// 生产工具目录：`tool_catalog()` 加上按档位重写的 `task` 定义。
///
/// `task` 在 Node 的 `toolDefinitions` 里位于 `run_command` 之后、`update_plan` 之前；
/// 追加到末尾会让模型请求的工具前缀与 Node 漂移，所以按原位置插入。
pub fn tool_catalog_with_task(runtime: &TaskRuntime) -> Vec<Value> {
    let mut catalog = crate::routes_prompt::tool_catalog_for(runtime.root_provider.as_ref());
    // 档位白名单（Node `computeTools` 的 `profileTools` 过滤）：极简档只留 read_file /
    // run_command；task / admit 是编排通道，始终保留。
    if let Some(profile_tools) = runtime.profile_tools.as_deref() {
        catalog.retain(|tool| profile_allows_name(Some(profile_tools), tool_name(tool)));
    }
    insert_task_definition(&mut catalog, task_tool_definition(runtime));
    catalog
}

/// `profileAllowsTool` 按名字判定（`task` / `admit` 始终放行）；`None` = 档位不裁剪。
pub fn profile_allows_name(profile_tools: Option<&[String]>, name: &str) -> bool {
    match profile_tools {
        None => true,
        Some(tools) => name == "task" || name == "admit" || tools.iter().any(|tool| tool == name),
    }
}

/// `task` 工具定义（`meow-tools` 的静态版本）叠加 Node 的三段动态改写。
pub fn task_tool_definition(runtime: &TaskRuntime) -> Value {
    task_tool_definition_from(&runtime.config)
}

fn insert_task_definition(tools: &mut Vec<Value>, definition: Value) {
    let index = tools
        .iter()
        .position(|tool| tool_name(tool) == "update_plan")
        .unwrap_or(tools.len());
    tools.insert(index, definition);
}

fn task_tool_definition_from(config: &TaskConfig) -> Value {
    let mut definition = meow_tools::tool_definitions()
        .as_array()
        .and_then(|tools| tools.iter().find(|tool| tool_name(tool) == "task").cloned())
        .unwrap_or(Value::Null);

    // `withSubagentProviderHint`：可选 provider 列表拼进描述，模型才看得见。
    let providers = crate::provider_registry::providers();
    let options: Vec<String> = providers
        .iter()
        .filter(|provider| provider_enabled(provider))
        .map(|provider| {
            let id = provider
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let name = provider
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let model = provider
                .get("model")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let levels = provider
                .get("reasoningLevels")
                .and_then(Value::as_array)
                .map(|levels| {
                    let names: Vec<&str> = levels.iter().filter_map(Value::as_str).collect();
                    if names.is_empty() {
                        String::new()
                    } else {
                        format!("; reasoning: {}", names.join("|"))
                    }
                })
                .unwrap_or_default();
            format!("{id} ({name}/{model}{levels})")
        })
        .collect();
    if !options.is_empty() {
        append_description(
            &mut definition,
            &format!(
                " Optional subagent providers: {}. Use provider/reasoning_effort only when a faster or different model is clearly better.",
                options.join("; ")
            ),
        );
    }

    // `withSubagentBudgetHint`：并发上限（同时运行，空出名额可继续派）。
    let max = config.max_foreground;
    let unit = if max == 1 { "subagent" } else { "subagents" };
    append_description(
        &mut definition,
        &format!(
            " At most {max} foreground {unit} may run at once; finished slots can be reused in the same turn (background: at most {} at once). Calls over the concurrency cap are rejected — wait for a slot instead of dropping work.",
            meow_agents::MAX_BACKGROUND_SUBAGENTS
        ),
    );

    // `withSubagentRoles`：agent_type 枚举与说明都按档位重建。
    let hints: Vec<String> = config
        .allowed_roles
        .iter()
        .map(|role| match agent_hint(role) {
            Some(hint) => format!("{role}={hint}"),
            None => role.clone(),
        })
        .collect();
    let description = format!(
        "Pick the role via agent_type. {} allows: {}.",
        config.profile_name,
        hints.join("; ")
    );
    if let Some(properties) = definition
        .pointer_mut("/function/parameters/properties")
        .and_then(Value::as_object_mut)
    {
        if let Some(Value::Object(agent_type)) = properties.get_mut("agent_type") {
            agent_type.insert(
                "enum".to_owned(),
                Value::Array(
                    config
                        .allowed_roles
                        .iter()
                        .map(|role| Value::String(role.clone()))
                        .collect(),
                ),
            );
            agent_type.insert("description".to_owned(), Value::String(description));
        }
    }
    definition
}

fn agent_hint(role: &str) -> Option<&'static str> {
    agent_role_hints()
        .iter()
        .find(|(agent, _)| agent.as_str() == role)
        .map(|(_, hint)| *hint)
}

fn append_description(definition: &mut Value, suffix: &str) {
    if let Some(function) = definition
        .get_mut("function")
        .and_then(Value::as_object_mut)
    {
        if let Some(Value::String(description)) = function.get_mut("description") {
            description.push_str(suffix);
        }
    }
}

pub(crate) fn tool_name(tool: &Value) -> &str {
    tool.get("function")
        .and_then(|function| function.get("name"))
        .and_then(Value::as_str)
        .unwrap_or_default()
}

fn parent_approval_mode(store: &SessionStore) -> String {
    normalize_approval_mode(
        last_setting(store.entries(), "approvalMode")
            .and_then(|value| value.as_string().map(JsString::to_string_lossy)),
    )
}

/// 子会话头的 `traceId`；没有就回落会话 id（与 `HostSession::run_turn` 同口径）。
fn trace_id(store: &SessionStore, session_id: &str) -> String {
    store
        .entries()
        .first()
        .and_then(|header| header.get("traceId"))
        .and_then(|value| value.as_string())
        .and_then(JsString::to_utf8)
        .unwrap_or_else(|| session_id.to_owned())
}

/// `session.currentPlan.steps`：从末尾找最后一条 `plan` 条目（`session-store.ts:1269`）。
fn plan_steps(entries: &[JsValue]) -> Vec<meow_core::task::PlanStep> {
    for entry in entries.iter().rev() {
        let Some(text) = entry.stringify() else {
            continue;
        };
        let Ok(value) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        if value.get("type").and_then(Value::as_str) != Some("plan") {
            continue;
        }
        return value
            .get("steps")
            .and_then(Value::as_array)
            .map(|steps| {
                steps
                    .iter()
                    .filter_map(|step| {
                        Some(meow_core::task::PlanStep {
                            title: step.get("title")?.as_str()?.to_owned(),
                            status: step.get("status")?.as_str()?.to_owned(),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
    }
    Vec::new()
}

/// `resolveSubagentProvider`（`runtime.ts`）：请求 id（启用）→ 父 provider（启用）→
/// 第一个启用的 → 第一项。
fn resolve_provider(providers: &[Value], root: &Value, requested: Option<&str>) -> Value {
    let requested = requested.map(str::trim).filter(|id| !id.is_empty());
    if let Some(requested) = requested {
        if let Some(provider) = providers
            .iter()
            .find(|provider| provider_enabled(provider) && provider_id(provider) == Some(requested))
        {
            return provider.clone();
        }
    }
    let root_id = provider_id(root);
    if let Some(provider) = providers
        .iter()
        .find(|provider| provider_enabled(provider) && provider_id(provider) == root_id)
    {
        return provider.clone();
    }
    if let Some(provider) = providers.iter().find(|provider| provider_enabled(provider)) {
        return provider.clone();
    }
    providers.first().cloned().unwrap_or_else(|| root.clone())
}

fn provider_enabled(provider: &Value) -> bool {
    provider.get("enabled").and_then(Value::as_bool) != Some(false)
}

fn provider_id(provider: &Value) -> Option<&str> {
    provider.get("id").and_then(Value::as_str)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    use meow_session::CreateOptions;
    use serde_json::json;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "meow-server-task-runtime-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn session_with_settings(name: &str, settings: &[Value]) -> (PathBuf, SessionStore) {
        let dir = temp_dir(name);
        let path = dir.join("parent.jsonl");
        let mut store = SessionStore::create(&path, "C:/workspace", &CreateOptions::default())
            .expect("create session");
        for setting in settings {
            let value = JsValue::parse(&setting.to_string()).expect("setting is JSON");
            store
                .append_session_settings(&value)
                .expect("append settings");
        }
        store.flush().expect("flush");
        (dir, store)
    }

    fn stub_provider() -> Value {
        json!({
            "id": "p",
            "name": "Stub",
            "protocol": "openai-chat-completions",
            "baseUrl": "http://127.0.0.1:9/v1",
            "apiKey": "k",
            "model": "m",
            "contextWindow": 128000,
            "maxTokens": 4096,
        })
    }

    #[test]
    fn profile_defaults_and_override_follow_the_node_registry() {
        let standard = agent_profile_for("standard").profile().unwrap();
        let fallback = profile_runtime_for(standard, None);
        assert_eq!(fallback.max_foreground, 3);
        assert_eq!(fallback.max_depth, 2);
        assert_eq!(
            fallback.allowed_roles,
            vec![
                "general",
                "explore",
                "planner",
                "implementer",
                "reviewer",
                "verifier",
                "custom"
            ]
        );
        // `RuntimeSettings::subagent_limit_for` 的覆盖优先于档位内置值。
        assert_eq!(profile_runtime_for(standard, Some(7)).max_foreground, 7);

        let minimal = agent_profile_for("minimal").profile().unwrap();
        let minimal = profile_runtime_for(minimal, None);
        assert_eq!(minimal.max_foreground, 1);
        assert_eq!(minimal.max_depth, 1);
        assert_eq!(minimal.allowed_roles, vec!["general", "explore"]);
        assert_eq!(
            minimal.tools,
            Some(vec!["read_file".to_owned(), "run_command".to_owned()])
        );
    }

    #[test]
    fn minimal_profile_filters_the_root_tool_catalog() {
        let (dir, store) =
            session_with_settings("minimal", &[serde_json::json!({"agentProfile":"minimal"})]);
        let runtime = production(&store, &dir, stub_provider());
        assert_eq!(
            runtime.profile_tools,
            Some(vec!["read_file".to_owned(), "run_command".to_owned()])
        );
        let catalog = tool_catalog_with_task(&runtime);
        let names: Vec<&str> = catalog.iter().map(tool_name).collect();
        assert!(names.contains(&"read_file"));
        assert!(names.contains(&"run_command"));
        assert!(names.contains(&"task"));
        assert!(!names.contains(&"write_file"));
        assert!(!names.contains(&"grep"));
        assert!(!names.contains(&"web_fetch"));
    }

    #[test]
    fn reviewer_role_carries_the_node_prompt_tools_and_read_only_mode() {
        let (dir, store) = session_with_settings("reviewer", &[]);
        let runtime = production(&store, &dir, stub_provider());
        let reviewer = runtime.roles.get("reviewer").expect("reviewer role");
        assert!(
            reviewer
                .system_prompt
                .starts_with("You are an independent Reviewer subagent")
        );
        assert_eq!(reviewer.approval_mode, "read-only");
        assert_eq!(reviewer.provider["id"], "p");
        assert_eq!(reviewer.provider["model"], "m");
        let names: Vec<&str> = reviewer.tools.iter().map(tool_name).collect();
        assert!(names.contains(&"read_file"));
        assert!(names.contains(&"grep"));
        assert!(names.contains(&"git"));
        // 角色白名单里的工具现在都有执行器（`diagnostics` 是 LSP 扫描、`run_code` 是沙箱）
        assert!(names.contains(&"diagnostics"));
        assert!(names.contains(&"run_code"));
        // reviewer 是只读角色：写工具即便在档位白名单里也不能发
        assert!(!names.contains(&"write_file"));
        assert!(!names.contains(&"task"));
    }

    #[test]
    fn task_definition_rewrites_roles_budget_and_keeps_the_node_order() {
        let config = TaskConfig {
            profile_name: "标准 Agent".to_owned(),
            max_foreground: 1,
            budget: SUBAGENT_BUDGET_PER_TURN,
            max_depth: 2,
            depth: 0,
            sessions_dir: "C:/sessions".to_owned(),
            trace_id: "t".to_owned(),
            allowed_roles: vec!["general".to_owned(), "explore".to_owned()],
            plan_steps: Vec::new(),
        };
        let definition = task_tool_definition_from(&config);
        let description = definition["function"]["description"]
            .as_str()
            .expect("task description");
        assert!(description.contains("At most 1 foreground subagent may run at once"));
        let agent_type = &definition["function"]["parameters"]["properties"]["agent_type"];
        assert_eq!(agent_type["enum"], json!(["general", "explore"]));
        assert_eq!(
            agent_type["description"].as_str().unwrap(),
            "Pick the role via agent_type. 标准 Agent allows: general=all tools; explore=read-only search."
        );

        // `task` 插在 Node 的原始位置：`run_command` 之后、`update_plan` 之前。
        let runtime = TaskRuntime::new(config, Vec::<(String, SubagentRoleConfig)>::new());
        let catalog = tool_catalog_with_task(&runtime);
        let names: Vec<&str> = catalog.iter().map(tool_name).collect();
        let task_at = names.iter().position(|name| *name == "task").unwrap();
        let update_plan_at = names
            .iter()
            .position(|name| *name == "update_plan")
            .unwrap();
        assert_eq!(task_at + 1, update_plan_at);
    }

    #[test]
    fn plan_steps_come_from_the_last_plan_entry() {
        let (dir, mut store) = session_with_settings("plan", &[]);
        store
            .append_plan(
                &JsValue::parse(r#"[{"title":"first","status":"completed"}]"#)
                    .expect("old plan steps"),
                Some(meow_session::json::JsString::from("old")),
            )
            .expect("append old plan");
        store
            .append_plan(
                &JsValue::parse(
                    r#"[{"title":"read the diff","status":"in_progress"},{"title":"report","status":"pending"}]"#,
                )
                .expect("plan steps"),
                None,
            )
            .expect("append plan");
        store.flush().expect("flush");
        assert_eq!(
            plan_steps(store.entries()),
            vec![
                meow_core::task::PlanStep {
                    title: "read the diff".to_owned(),
                    status: "in_progress".to_owned(),
                },
                meow_core::task::PlanStep {
                    title: "report".to_owned(),
                    status: "pending".to_owned(),
                },
            ]
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn provider_resolution_matches_resolve_subagent_provider() {
        let root = json!({ "id": "root", "enabled": true });
        let providers = vec![
            json!({ "id": "off", "enabled": false }),
            json!({ "id": "aux", "enabled": true }),
            json!({ "id": "root", "enabled": true }),
        ];
        // 请求的 provider 停用 → 回落父 provider。
        assert_eq!(
            resolve_provider(&providers, &root, Some("off"))["id"],
            "root"
        );
        // 请求命中 → 用请求项。
        assert_eq!(
            resolve_provider(&providers, &root, Some("aux"))["id"],
            "aux"
        );
        // 父 provider 不在表里 → 第一个启用的。
        let missing_root = json!({ "id": "missing", "enabled": true });
        assert_eq!(
            resolve_provider(&providers, &missing_root, None)["id"],
            "aux"
        );
        // 空表 → 原样回落父 provider。
        assert_eq!(resolve_provider(&[], &root, None)["id"], "root");
    }

    #[test]
    fn derive_role_overrides_follows_node_order_and_role_type_fallback() {
        let document = json!({
            "nodes": [
                { "id": "a", "type": "role", "data": { "role": "general", "systemPrompt": "first" } },
                { "id": "b", "type": "role", "data": { "role": "general", "tools": ["read_file", 5] } },
                { "id": "verifier-node", "type": "role", "data": { "systemPrompt": "  " } },
                { "id": "empty", "type": "role", "data": { "name": "no override" } },
                { "id": "not-role", "type": "gate", "data": { "role": "general", "systemPrompt": "x" } }
            ]
        });
        let overrides = derive_role_overrides(&document);
        assert_eq!(overrides.len(), 2);
        // 同角色后者整体覆盖（不是合并）：first 的提示词不再保留。
        assert_eq!(overrides["general"].system_prompt, None);
        assert_eq!(
            overrides["general"].tools,
            Some(vec!["read_file".to_owned()])
        );
        // 无 `data.role` 时回落节点 id；仅空白提示词也会被收集，但消费端 trim 后为空即忽略。
        assert_eq!(
            overrides["verifier-node"].system_prompt.as_deref(),
            Some("  ")
        );
        assert!(overrides["verifier-node"].tools.is_none());
        assert!(!overrides.contains_key("empty"));
    }

    #[test]
    fn role_override_changes_subagent_prompt_and_tools() {
        let root = temp_dir("role-override");
        let workspace = root.join("workspace");
        std::fs::create_dir_all(&workspace).expect("workspace");
        let mut document = meow_store::harness_document::builtin_seed("standard");
        let nodes = document
            .get_mut("nodes")
            .and_then(Value::as_array_mut)
            .expect("seed nodes");
        let general = nodes
            .iter_mut()
            .find(|node| {
                node.get("type").and_then(Value::as_str) == Some("role")
                    && (node.get("id").and_then(Value::as_str) == Some("general")
                        || node.pointer("/data/role").and_then(Value::as_str) == Some("general"))
            })
            .expect("standard seed carries a general role node");
        let data = general
            .get_mut("data")
            .and_then(Value::as_object_mut)
            .expect("role data");
        data.insert(
            "systemPrompt".to_owned(),
            Value::String("Custom general prompt".to_owned()),
        );
        data.insert("tools".to_owned(), json!(["read_file", "task"]));
        let saved = meow_store::harness_document::save_document(&workspace, &document, "custom-1")
            .expect("save harness");
        assert!(
            saved.valid,
            "seed override document must stay valid: {:?}",
            saved.errors
        );

        let path = root.join("sessions").join("parent.jsonl");
        std::fs::create_dir_all(path.parent().expect("session dir")).expect("sessions dir");
        let mut store = SessionStore::create(
            &path,
            workspace.to_str().expect("workspace utf8"),
            &CreateOptions::default(),
        )
        .expect("create session");
        let setting = JsValue::parse(&json!({ "harnessArchitecture": "custom-1" }).to_string())
            .expect("setting");
        store
            .append_session_settings(&setting)
            .expect("append settings");
        store.flush().expect("flush");

        let runtime = production(&store, root.join("sessions").as_path(), stub_provider());
        let general = runtime.roles.get("general").expect("general role");
        assert!(general.system_prompt.ends_with("Custom general prompt"));
        assert!(
            general.system_prompt.len() > "Custom general prompt".len() + 2,
            "baseline prompt stays before the override segment"
        );
        let names: Vec<&str> = general.tools.iter().map(tool_name).collect();
        assert_eq!(
            names,
            vec!["read_file"],
            "override allowlist + task stripped"
        );
        let _ = store.close();
        let _ = std::fs::remove_dir_all(&root);
    }
}
