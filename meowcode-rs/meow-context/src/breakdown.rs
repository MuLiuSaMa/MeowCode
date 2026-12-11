//! 对话消息的细分占用（↔ `breakdownMessages`）。
//!
//! 三桶明细（system / tools / messages）只能说明「多大」，说明不了「谁在吃」；
//! 按工具名与角色拆开，才能判断该收紧哪个工具的输出上限、哪个注入该改成仅本次请求。

use serde_json::Value;

use crate::estimate::{
    IMAGE_TOKEN_ESTIMATE, estimate_document_tokens, estimate_message_tokens, estimate_tokens,
};
use crate::js;
use crate::messages::is_injected_user_message;
use crate::shape::{array_field, non_empty_array, role, string_field};

/// 工具结果桶里的一项：`name` 用 `Value` 而不是 `String`，
/// 是因为 Node 的 `Map` 允许任意键（`message.name` 理论上可以是数字）。
#[derive(Debug, Clone, PartialEq)]
pub struct ToolResultEntry {
    pub name: Value,
    pub tokens: f64,
}

impl ToolResultEntry {
    /// 序列化形状：`{ name, tokens }`（键序与 Node 的对象字面量一致）。
    pub fn to_value(&self) -> Value {
        js::object(vec![
            ("name", self.name.clone()),
            ("tokens", js::number_value(self.tokens)),
        ])
    }
}

/// 各桶互斥，加总恒等于消息总量。
#[derive(Debug, Clone, PartialEq)]
pub struct MessageBreakdown {
    pub system: f64,
    /// 工具结果，按 token 降序；超出 `topTools` 的合并成 "other tools"。
    pub tool_results: Vec<ToolResultEntry>,
    pub user_text: f64,
    pub assistant_text: f64,
    /// 运行时注入的 user 消息（模式提示、@mention 文件上下文、harness 等）。
    pub injected: f64,
    /// 图片与文档：唯一能靠删减直接回收的部分。
    pub media: f64,
    /// 工具调用参数等其余部分。
    pub other: f64,
    pub total: f64,
}

impl MessageBreakdown {
    /// 序列化形状：键序与 Node 的返回值字面量逐字一致。
    pub fn to_value(&self) -> Value {
        js::object(vec![
            ("system", js::number_value(self.system)),
            (
                "toolResults",
                Value::Array(
                    self.tool_results
                        .iter()
                        .map(ToolResultEntry::to_value)
                        .collect(),
                ),
            ),
            ("userText", js::number_value(self.user_text)),
            ("assistantText", js::number_value(self.assistant_text)),
            ("injected", js::number_value(self.injected)),
            ("media", js::number_value(self.media)),
            ("other", js::number_value(self.other)),
            ("total", js::number_value(self.total)),
        ])
    }
}

/// 把对话消息拆成可归因的几类（看板用，纯估算）。
///
/// `top_tools` 走 `Array.prototype.slice` 的下标语义（负数从末尾数起、小数向零取整），
/// 缺省 8。
pub fn breakdown_messages(messages: &[Value], top_tools: Option<f64>) -> MessageBreakdown {
    // Vec + 线性查找：保持插入顺序（JS 的 Map 是有序的），工具数只有几十个。
    let mut tool_tokens: Vec<(Value, f64)> = Vec::new();
    let mut system = 0.0;
    let mut user_text = 0.0;
    let mut assistant_text = 0.0;
    let mut injected = 0.0;
    let mut media = 0.0;
    let mut other = 0.0;

    for message in messages {
        let total = estimate_message_tokens(message);
        let media_tokens = media_tokens(message);
        media += media_tokens;
        let rest = js::max(0.0, total - media_tokens);

        match role(message) {
            Some("system") => system += rest,
            Some("tool") => {
                let name = message.get("name").cloned().unwrap_or(Value::Null);
                // `message.name ?? "tool"`：null / undefined 才回落，其它值原样当键。
                let name = if name.is_null() {
                    Value::String("tool".to_owned())
                } else {
                    name
                };
                match tool_tokens.iter_mut().find(|(key, _)| *key == name) {
                    Some(entry) => entry.1 += rest,
                    None => tool_tokens.push((name, rest)),
                }
            }
            Some("user") => {
                if is_injected_user_message(message) {
                    injected += rest;
                } else {
                    user_text += rest;
                }
            }
            Some("assistant") => {
                // 工具调用参数是「怎么调」的开销，不是正文：切进 other，避免虚高正文占比。
                // 注意这里用的是文本口径（4 字符/token），与 estimateMessageTokens
                // 内部的 JSON 口径不同——照抄即可，差一个比值就会让看板数字对不上总量。
                let call_tokens = non_empty_array(message, "tool_calls")
                    .map(|calls| {
                        calls.iter().fold(0.0, |sum, call| {
                            let function = call.get("function");
                            sum + estimate_tokens(
                                function.and_then(|f| string_field(f, "name")).unwrap_or(""),
                                None,
                            ) + estimate_tokens(
                                function
                                    .and_then(|f| string_field(f, "arguments"))
                                    .unwrap_or(""),
                                None,
                            )
                        })
                    })
                    .unwrap_or(0.0);
                assistant_text += js::max(0.0, rest - call_tokens);
                other += js::min(rest, call_tokens);
            }
            // native_compaction 等其余角色落进 other。
            _ => other += rest,
        }
    }

    // 比较器是 `b.tokens - a.tokens`：NaN 差值按 0 处理（规范把 NaN 当成 +0），
    // 并且 sort 必须稳定 —— 并列的工具要保持首次出现的顺序。
    let mut sorted: Vec<ToolResultEntry> = tool_tokens
        .into_iter()
        .map(|(name, tokens)| ToolResultEntry { name, tokens })
        .collect();
    sorted.sort_by(|a, b| {
        let difference = b.tokens - a.tokens;
        if difference < 0.0 {
            std::cmp::Ordering::Less
        } else if difference > 0.0 {
            std::cmp::Ordering::Greater
        } else {
            std::cmp::Ordering::Equal
        }
    });

    let top = top_tools.unwrap_or(8.0);
    // slice(0, topTools) 与 slice(topTools) 共用同一个下标；topTools 为负时从末尾数起。
    let (_, end) = js::slice_bounds(sorted.len(), 0.0, Some(top));
    let tail_tokens = sorted[end..]
        .iter()
        .fold(0.0, |sum, item| sum + item.tokens);
    let mut tool_results = sorted[..end].to_vec();
    if tail_tokens > 0.0 {
        tool_results.push(ToolResultEntry {
            name: Value::String("other tools".to_owned()),
            tokens: tail_tokens,
        });
    }

    // 加总顺序必须与 Node 的表达式一致（浮点加法不满足结合律）。
    let tools_total = tool_results.iter().fold(0.0, |sum, item| sum + item.tokens);
    let total = system + user_text + assistant_text + injected + media + other + tools_total;

    MessageBreakdown {
        system,
        tool_results,
        user_text,
        assistant_text,
        injected,
        media,
        other,
        total,
    }
}

/// 图片与文档的估算（与 `estimateMessageTokens` 内部口径一致，但独立重算一遍）。
fn media_tokens(message: &Value) -> f64 {
    let images = non_empty_array(message, "images")
        .map(|items| items.len() as f64 * IMAGE_TOKEN_ESTIMATE)
        .unwrap_or(0.0);
    // `message.documents ?? []`：null / 缺省按空数组。
    let documents = array_field(message, "documents")
        .map(|items| {
            items.iter().fold(0.0, |sum, document| {
                sum + estimate_document_tokens(document)
            })
        })
        .unwrap_or(0.0);
    images + documents
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tool_message(name: &str, content: &str, id: &str) -> Value {
        json!({"role":"tool","content":content,"tool_call_id":id,"name":name})
    }

    #[test]
    fn buckets_are_disjoint_and_sum_to_total() {
        let messages = vec![
            json!({"role":"system","content":"系统提示"}),
            json!({"role":"user","content":"看图","images":[{"data":"a"}]}),
            json!({"role":"assistant","content":"正文","tool_calls":[{"id":"c1","type":"function","function":{"name":"read_file","arguments":"{}"}}]}),
            tool_message("read_file", "内容", "c1"),
        ];
        let breakdown = breakdown_messages(&messages, None);
        assert_eq!(breakdown.media, 1500.0);
        assert_eq!(breakdown.tool_results.len(), 1);
        let sum = breakdown.system
            + breakdown.user_text
            + breakdown.assistant_text
            + breakdown.injected
            + breakdown.media
            + breakdown.other
            + breakdown.tool_results[0].tokens;
        assert_eq!(sum, breakdown.total);
    }

    #[test]
    fn ties_keep_insertion_order_and_tail_merges_into_other_tools() {
        let messages = vec![
            tool_message("zeta", &"a".repeat(40), "c1"),
            tool_message("alpha", &"b".repeat(40), "c2"),
        ];
        let breakdown = breakdown_messages(&messages, Some(1.0));
        assert_eq!(breakdown.tool_results[0].name, json!("zeta"));
        assert_eq!(breakdown.tool_results[1].name, json!("other tools"));
    }

    #[test]
    fn tail_always_merges_because_of_the_fixed_overhead() {
        // 每条消息至少 4 token，尾部合计恒 > 0，所以只要有截断就一定多出 other tools。
        let messages = vec![
            tool_message("read_file", "", "c1"),
            tool_message("run_command", "", "c2"),
        ];
        let breakdown = breakdown_messages(&messages, Some(1.0));
        assert_eq!(breakdown.tool_results.len(), 2);
        assert_eq!(breakdown.tool_results[0].name, json!("read_file"));
        assert_eq!(breakdown.tool_results[1].name, json!("other tools"));

        // 没有截断就没有 other tools。
        let whole = breakdown_messages(&messages, Some(2.0));
        assert_eq!(whole.tool_results.len(), 2);
        assert!(
            whole
                .tool_results
                .iter()
                .all(|entry| entry.name != json!("other tools"))
        );
    }

    #[test]
    fn negative_top_tools_follows_slice_semantics() {
        let messages = vec![
            tool_message("read_file", &"a".repeat(400), "c1"),
            tool_message("run_command", &"b".repeat(200), "c2"),
        ];
        let breakdown = breakdown_messages(&messages, Some(-1.0));
        assert_eq!(breakdown.tool_results.len(), 2);
        assert_eq!(breakdown.tool_results[1].name, json!("other tools"));
    }

    #[test]
    fn key_order_matches_the_node_object_literal() {
        let breakdown = breakdown_messages(&[], None);
        let keys: Vec<String> = breakdown
            .to_value()
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect();
        assert_eq!(
            keys,
            [
                "system",
                "toolResults",
                "userText",
                "assistantText",
                "injected",
                "media",
                "other",
                "total"
            ]
        );
    }
}
