//! Anthropic 的工具目录：按缓存计划在锚点工具上打 `cache_control`。
//!
//! 与 `src/agent/anthropic.ts` 的 `anthropicTools` 逐条对齐。
//!
//! 这是 anthropic 出站链路里自洽的一块（`toAnthropicMessages` 的消息侧断点与 `buildBody`
//! 还没接）。工具目录的断点位置同样影响缓存前缀：锚点之后追加工具，旧断点位置不变，
//! 旧工具段仍可命中。

use serde_json::Value;

use crate::cache_plan::{Breakpoint, CachePlan};

/// `anthropicTools(tools, plan, cacheAnchorIndex?)`。
///
/// `tools` 是 Node 内部 `ToolDefinition[]` 的 JSON（`{ type, function: { name, description,
/// parameters } }`），输出是 Anthropic 线上形状（`{ name, description, input_schema }`）。
///
/// 锚点默认是最后一个工具；显式给定时夹到 `[0, tools.length - 1]`——追加工具后旧断点位置
/// 不变，旧工具段仍可命中。`tools` 断点不在计划里时（如 Qwen 画像）自然不打。
pub fn anthropic_tools(
    tools: &[Value],
    plan: &CachePlan,
    cache_anchor_index: Option<usize>,
) -> Vec<Value> {
    let tag = plan
        .has_breakpoint(Breakpoint::Tools)
        .then(|| plan.cache_tag())
        .flatten();
    let anchor = if tools.is_empty() {
        None
    } else {
        let last = tools.len() - 1;
        Some(cache_anchor_index.unwrap_or(last).clamp(0, last))
    };
    tools
        .iter()
        .enumerate()
        .map(|(index, tool)| {
            let function = tool.get("function");
            let mut out = serde_json::Map::new();
            out.insert(
                "name".to_owned(),
                function
                    .and_then(|f| f.get("name"))
                    .cloned()
                    .unwrap_or(Value::Null),
            );
            out.insert(
                "description".to_owned(),
                function
                    .and_then(|f| f.get("description"))
                    .cloned()
                    .unwrap_or(Value::Null),
            );
            out.insert(
                "input_schema".to_owned(),
                function
                    .and_then(|f| f.get("parameters"))
                    .cloned()
                    .unwrap_or(Value::Null),
            );
            // tag 展开在最后：`cache_control` 是这个对象的最后一个键
            if Some(index) == anchor {
                if let Some(object) = tag.as_ref().and_then(Value::as_object) {
                    for (key, value) in object {
                        out.insert(key.clone(), value.clone());
                    }
                }
            }
            Value::Object(out)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache_plan::resolve_cache_plan;
    use serde_json::json;

    fn tool(name: &str) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": name,
                "description": format!("{name} 的说明"),
                "parameters": { "type": "object" },
            },
        })
    }

    fn native_plan() -> CachePlan {
        resolve_cache_plan(
            &json!({
                "protocol": "anthropic-messages",
                "baseUrl": "https://api.anthropic.com",
                "model": "claude-sonnet-4-5",
            }),
            false,
        )
    }

    #[test]
    fn the_anchor_defaults_to_the_last_tool() {
        let tools = vec![tool("a"), tool("b"), tool("c")];
        let out = anthropic_tools(&tools, &native_plan(), None);
        assert_eq!(out.len(), 3);
        assert!(out[0].get("cache_control").is_none());
        assert!(out[1].get("cache_control").is_none());
        assert_eq!(out[2]["cache_control"], json!({ "type": "ephemeral" }));
        // cache_control 是最后一个键
        let keys: Vec<&String> = out[2].as_object().unwrap().keys().collect();
        assert_eq!(
            keys,
            ["name", "description", "input_schema", "cache_control"]
        );
        // 内部形状转成线上形状：parameters → input_schema
        assert_eq!(out[2]["input_schema"], json!({ "type": "object" }));
        assert_eq!(out[2]["name"], "c");
    }

    #[test]
    fn an_explicit_anchor_is_clamped_into_range() {
        let tools = vec![tool("a"), tool("b")];
        // 超出上界：夹到最后一个
        let out = anthropic_tools(&tools, &native_plan(), Some(9));
        assert!(out[1].get("cache_control").is_some());
        assert!(out[0].get("cache_control").is_none());
        // 显式指到第一个
        let out = anthropic_tools(&tools, &native_plan(), Some(0));
        assert!(out[0].get("cache_control").is_some());
        assert!(out[1].get("cache_control").is_none());
    }

    #[test]
    fn no_tools_means_no_anchor_and_no_output() {
        assert!(anthropic_tools(&[], &native_plan(), None).is_empty());
    }

    #[test]
    fn a_profile_without_the_tools_breakpoint_never_tags() {
        // Qwen 画像只有 system0 / tail
        let qwen = resolve_cache_plan(
            &json!({
                "protocol": "anthropic-messages",
                "baseUrl": "https://dashscope.aliyuncs.com",
                "model": "qwen3-max",
            }),
            false,
        );
        let out = anthropic_tools(&[tool("a")], &qwen, None);
        assert!(out[0].get("cache_control").is_none());
    }

    #[test]
    fn a_one_hour_plan_carries_the_ttl() {
        let plan = resolve_cache_plan(
            &json!({
                "protocol": "anthropic-messages",
                "baseUrl": "https://api.anthropic.com",
                "model": "claude-x",
                "cacheTtl": "1h",
            }),
            false,
        );
        let out = anthropic_tools(&[tool("a")], &plan, None);
        assert_eq!(
            out[0]["cache_control"],
            json!({ "type": "ephemeral", "ttl": "1h" })
        );
    }

    #[test]
    fn a_disabled_plan_tags_nothing() {
        let mut plan = native_plan();
        plan.enabled = false;
        let out = anthropic_tools(&[tool("a")], &plan, None);
        assert!(out[0].get("cache_control").is_none());
    }
}
