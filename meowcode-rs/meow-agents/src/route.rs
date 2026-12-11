//! `GET /agent-definitions` 的载荷（对齐 `src/server/server.ts` 的路由体）。
//!
//! 架构图右侧面板只读展示（工具、系统提示词、门禁绑定）与架构页菜单 / 聊天框切换器的数据源。
//! 键序与 Node 的对象字面量一致：顶层 `definitions` / `profiles` / `tools`；角色条目
//! `name` / `description` / `tools` / `readOnly` / `expectedGates` / `injectInstructions` /
//! `systemPrompt`；档位条目 `id` / `name` / `tagline` / `description` / `roles` / `tools` /
//! `maxSubagents` / `prompt`。
//!
//! 载荷会进前端状态并被 diff 展示，键序漂移会刷出无意义的「全量变更」。

use serde_json::{Map, Value};

use crate::profiles::{agent_profile_ids, agent_profiles};
use crate::roles::{agent_role_names, builtin_agents};

/// 构造 `GET /agent-definitions` 的 JSON 响应体。
pub fn agent_definitions_payload() -> Value {
    let definitions: Vec<Value> = agent_role_names()
        .iter()
        .filter_map(|role| {
            builtin_agents()
                .iter()
                .find(|agent| agent.name == role.as_str())
        })
        .map(|definition| {
            let mut entry = Map::new();
            entry.insert("name".into(), Value::from(definition.name.as_ref()));
            entry.insert(
                "description".into(),
                Value::from(definition.description.as_ref()),
            );
            entry.insert(
                "tools".into(),
                match definition.sorted_tools() {
                    Some(tools) => Value::from(tools),
                    None => Value::Null,
                },
            );
            entry.insert("readOnly".into(), Value::from(definition.is_read_only()));
            entry.insert(
                "expectedGates".into(),
                Value::from(
                    definition
                        .gates()
                        .iter()
                        .map(|gate| gate.as_ref())
                        .collect::<Vec<_>>(),
                ),
            );
            entry.insert(
                "injectInstructions".into(),
                Value::from(definition.injects_instructions()),
            );
            entry.insert(
                "systemPrompt".into(),
                Value::from(definition.system_prompt.as_ref()),
            );
            Value::Object(entry)
        })
        .collect();

    let profiles: Vec<Value> = agent_profile_ids()
        .iter()
        .filter_map(|id| {
            agent_profiles()
                .iter()
                .find(|profile| profile.id == id.as_str())
        })
        .map(|profile| {
            let mut entry = Map::new();
            entry.insert("id".into(), Value::from(profile.id.as_ref()));
            entry.insert("name".into(), Value::from(profile.name.as_ref()));
            entry.insert("tagline".into(), Value::from(profile.tagline.as_ref()));
            entry.insert(
                "description".into(),
                Value::from(profile.description.as_ref()),
            );
            entry.insert(
                "roles".into(),
                Value::from(
                    profile
                        .roles
                        .iter()
                        .map(|role| role.as_ref())
                        .collect::<Vec<_>>(),
                ),
            );
            entry.insert(
                "tools".into(),
                match profile.sorted_tools() {
                    Some(tools) => Value::from(tools),
                    None => Value::Null,
                },
            );
            entry.insert("maxSubagents".into(), Value::from(profile.max_subagents));
            entry.insert("prompt".into(), Value::from(profile.prompt.as_ref()));
            Value::Object(entry)
        })
        .collect();

    let mut payload = Map::new();
    payload.insert("definitions".into(), Value::from(definitions));
    payload.insert("profiles".into(), Value::from(profiles));
    payload.insert("tools".into(), Value::from(meow_tools::tool_names()));
    Value::Object(payload)
}
