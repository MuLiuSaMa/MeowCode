//! 消息序列的整形（↔ `repairToolPairs` / `buildMessageUnits` / 两个谓词）。
//!
//! 这里的顺序与去重逐条对齐 Node：裁剪与压缩都依赖「单元边界不能拆散工具配对」，
//! 少留一条 tool 结果或多发一次重复结果，都会让服务商直接 400。

use serde_json::{Map, Value};

use crate::js;
use crate::shape::{non_empty_array, role, string_field};

/// 轻量压缩档位：最近 2 个单元逐字保留。
pub const SHRINK_KEEP_RECENT_UNITS: usize = 2;
/// 轻量压缩档位：单条工具输出保留的字符上限。
pub const SHRINK_MAX_CHARS: usize = 1_200;

/// 压缩摘要的前缀（本地摘要载体）。
const COMPACTION_SUMMARY_PREFIX: &str = "Earlier conversation summary:";

/// 压缩载体：本地摘要或服务端原生压缩点。两者都是「更早历史」的替代，
/// 裁剪时必须无条件保留 —— 丢了等于整段失忆。
pub fn is_compaction_carrier(message: &Value) -> bool {
    role(message) == Some("native_compaction") || is_compaction_summary_message(message)
}

fn is_compaction_summary_message(message: &Value) -> bool {
    role(message) == Some("user")
        && string_field(message, "content")
            .is_some_and(|content| content.starts_with(COMPACTION_SUMMARY_PREFIX))
}

/// 运行时注入的 user 消息不算「用户回合」，裁剪时不能拿它当最后请求。
pub fn is_injected_user_message(message: &Value) -> bool {
    if role(message) != Some("user") {
        return false;
    }
    let Some(content) = string_field(message, "content") else {
        return false;
    };
    // 轮间注入的提示（prepareNextTurn）都是宿主注入：不能当成「最后一条真实用户消息」
    // 把其后所有单元强制保留（那会让裁剪失效）。
    content.starts_with(COMPACTION_SUMMARY_PREFIX)
        || content.starts_with("Runtime context:")
        || content.starts_with("[plan]")
        || content.starts_with("[workflow]")
        || content.starts_with("[context]")
        || content.starts_with("The user referenced these workspace files with @mentions.")
}

/// 判断一条 assistant 消息是否带工具调用。
fn is_tool_call_message(message: &Value) -> bool {
    role(message) == Some("assistant") && non_empty_array(message, "tool_calls").is_some()
}

/// `content?.trim()` / `reasoning?.trim()` 的真值判断：非字符串按「空」处理。
fn has_trimmed_text(message: &Value, key: &str) -> bool {
    string_field(message, key).is_some_and(|text| !js::trim_js(text).is_empty())
}

/// 修复落盘历史里的工具调用配对（中止回合、老会话缺工具结果）：
/// - assistant.tool_calls 中没有对应 tool 结果的调用会被移除；
/// - 找不到对应调用的孤儿 tool 消息会被丢弃；
/// - 移除后既无正文也无思考的空 assistant 消息会被丢弃。
///
/// 返回新数组，不修改入参。
pub fn repair_tool_pairs(messages: &[Value]) -> Vec<Value> {
    // 先收集「有结果的 callId」：tool_call_id 为空串 / 缺省时是 falsy，不算结果。
    let mut result_ids: Vec<Value> = Vec::new();
    for message in messages {
        if role(message) == Some("tool") {
            if let Some(id) = message.get("tool_call_id") {
                if js::truthy(id) && !result_ids.contains(id) {
                    result_ids.push(id.clone());
                }
            }
        }
    }

    let mut kept_call_ids: Vec<Value> = Vec::new();
    let mut emitted_results: Vec<Value> = Vec::new();
    let mut repaired: Vec<Value> = Vec::new();

    for message in messages {
        if role(message) == Some("tool") {
            // 同一个 callId 只保留第一条结果，避免旧版裁剪产生的重复 tool 消息。
            // 缺省 tool_call_id 在 JS 里是 undefined，集合里永远没有它 → 丢弃。
            let id = message.get("tool_call_id").cloned().unwrap_or(Value::Null);
            if kept_call_ids.contains(&id) && !emitted_results.contains(&id) {
                repaired.push(message.clone());
                emitted_results.push(id);
            }
            continue;
        }

        let calls = match non_empty_array(message, "tool_calls") {
            Some(calls) if role(message) == Some("assistant") => calls,
            _ => {
                repaired.push(message.clone());
                continue;
            }
        };

        let kept: Vec<Value> = calls
            .iter()
            .filter(|call| result_ids.contains(call.get("id").unwrap_or(&Value::Null)))
            .cloned()
            .collect();
        for call in &kept {
            kept_call_ids.push(call.get("id").cloned().unwrap_or(Value::Null));
        }

        let has_content = has_trimmed_text(message, "content");
        let has_reasoning = has_trimmed_text(message, "reasoning");

        if kept.is_empty() {
            if !has_content && !has_reasoning {
                continue;
            }
            // 去掉 tool_calls 后 content 不能保持 null
            // （没有工具调用的空 assistant 在部分网关会被拒绝）。
            let mut rest = message.as_object().cloned().unwrap_or_else(Map::new);
            rest.shift_remove("tool_calls");
            let content = match rest.get("content") {
                None | Some(Value::Null) => Value::String(String::new()),
                Some(content) => content.clone(),
            };
            // 展开语义：`{ ...rest, content }` —— content 已存在时原地覆盖（保持键序），
            // 不存在时追加到末尾。
            rest.insert("content".to_owned(), content);
            repaired.push(Value::Object(rest));
            continue;
        }

        // 引用稳定：配对完整时原样保留对象。增量传输（previous_response_id）靠
        // 「消息对象引用未变 ⇒ 内容未变」验证前缀可复用。
        if kept.len() == calls.len() {
            repaired.push(message.clone());
            continue;
        }
        let mut next = message.as_object().cloned().unwrap_or_else(Map::new);
        next.insert("tool_calls".to_owned(), Value::Array(kept));
        repaired.push(Value::Object(next));
    }

    repaired
}

/// 把消息切成不可拆的单元：
/// - 普通消息各自成组；
/// - assistant(tool_calls) 与紧随其后的 tool 结果永远成组；
/// - 没有前置 assistant 的孤儿 tool 直接丢弃。
///
/// 导出给压缩保留段复用：切段必须落在单元边界，避免拆散工具配对。
pub fn build_message_units(messages: &[Value]) -> Vec<Vec<Value>> {
    let mut units: Vec<Vec<Value>> = Vec::new();
    let mut index = 0;
    while index < messages.len() {
        let message = &messages[index];
        if role(message) == Some("tool") {
            index += 1;
            continue;
        }
        if !is_tool_call_message(message) {
            units.push(vec![message.clone()]);
            index += 1;
            continue;
        }
        let mut unit = vec![message.clone()];
        let mut cursor = index + 1;
        while cursor < messages.len() && role(&messages[cursor]) == Some("tool") {
            unit.push(messages[cursor].clone());
            cursor += 1;
        }
        units.push(unit);
        // 跳过已并入本单元的 tool 结果。
        index = cursor;
    }
    units
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn call(id: &str) -> Value {
        json!({"id":id,"type":"function","function":{"name":"read_file","arguments":"{}"}})
    }

    #[test]
    fn complete_pairs_are_kept_verbatim() {
        let messages = vec![
            json!({"role":"assistant","content":null,"tool_calls":[call("c1")]}),
            json!({"role":"tool","content":"结果","tool_call_id":"c1"}),
        ];
        assert_eq!(repair_tool_pairs(&messages), messages);
    }

    #[test]
    fn orphan_call_without_text_is_dropped() {
        let messages = vec![json!({"role":"assistant","content":"","tool_calls":[call("c1")]})];
        assert!(repair_tool_pairs(&messages).is_empty());
    }

    #[test]
    fn orphan_call_with_text_loses_its_tool_calls() {
        let messages = vec![json!({"role":"assistant","content":"正文","tool_calls":[call("c1")]})];
        let repaired = repair_tool_pairs(&messages);
        assert_eq!(repaired, vec![json!({"role":"assistant","content":"正文"})]);
    }

    #[test]
    fn null_content_only_survives_on_reasoning_and_is_filled_with_empty_string() {
        // content 为 null 不算有正文；只有 reasoning 能留住这条消息，
        // 而此时 content 不能保持 null（部分网关会拒绝空 assistant）。
        let messages = vec![json!({
            "role":"assistant",
            "content":null,
            "tool_calls":[call("c1")],
            "reasoning":"想了一下"
        })];
        let repaired = repair_tool_pairs(&messages);
        assert_eq!(
            repaired,
            vec![json!({"role":"assistant","content":"","reasoning":"想了一下"})],
            "content 原地被空串覆盖，键序不变"
        );

        let dropped = vec![json!({"role":"assistant","content":null,"tool_calls":[call("c1")]})];
        assert!(repair_tool_pairs(&dropped).is_empty());
    }

    #[test]
    fn duplicate_and_orphan_results_are_dropped() {
        let messages = vec![
            json!({"role":"assistant","content":null,"tool_calls":[call("c1")]}),
            json!({"role":"tool","content":"第一条","tool_call_id":"c1"}),
            json!({"role":"tool","content":"第二条","tool_call_id":"c1"}),
            json!({"role":"tool","content":"孤儿","tool_call_id":"c9"}),
        ];
        let repaired = repair_tool_pairs(&messages);
        assert_eq!(repaired.len(), 2);
        assert_eq!(repaired[1]["content"], json!("第一条"));
    }

    #[test]
    fn units_group_calls_with_their_results() {
        let messages = vec![
            json!({"role":"user","content":"读文件"}),
            json!({"role":"assistant","content":null,"tool_calls":[call("c1")]}),
            json!({"role":"tool","content":"内容","tool_call_id":"c1"}),
            json!({"role":"assistant","content":"回答"}),
        ];
        let units = build_message_units(&messages);
        assert_eq!(units.len(), 3);
        assert_eq!(units[1].len(), 2);
    }

    #[test]
    fn orphan_results_never_form_a_unit() {
        let messages = vec![
            json!({"role":"tool","content":"孤儿","tool_call_id":"c1"}),
            json!({"role":"assistant","content":"正文"}),
            json!({"role":"tool","content":"结果","tool_call_id":"c1"}),
        ];
        let units = build_message_units(&messages);
        assert_eq!(units.len(), 1);
        assert_eq!(units[0].len(), 1);
    }

    #[test]
    fn carriers_and_injected_messages() {
        assert!(is_compaction_carrier(
            &json!({"role":"native_compaction","content":"x"})
        ));
        assert!(is_compaction_carrier(
            &json!({"role":"user","content":"Earlier conversation summary: x"})
        ));
        assert!(!is_compaction_carrier(
            &json!({"role":"user","content":"x"})
        ));
        assert!(is_injected_user_message(
            &json!({"role":"user","content":"[plan] x"})
        ));
        assert!(!is_injected_user_message(
            &json!({"role":"assistant","content":"[plan] x"})
        ));
        assert!(!is_injected_user_message(
            &json!({"role":"user","content":null})
        ));
    }
}
