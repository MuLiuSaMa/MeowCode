//! 按上下文窗口裁剪历史（↔ `src/agent/context.ts` 的 `trimMessages` / `shrinkToolOutputs` /
//! `collectOldToolOutputs`）。
//!
//! 规则（保证请求合法、且最近的对话优先保留）：
//! - 预算内不改写任何消息：已发送过的历史一旦变动，前缀缓存就整段失效
//! - 超预算时先做轻量压缩：旧工具输出抽头尾，尽量不丢整轮对话
//! - **永远保留** 开头全部 system 消息（稳定提示 + 易变计划 / 摘要）
//! - 以「普通消息」或「assistant(tool_calls)+tool 结果」为不可拆单元，从最新往回保留
//! - 最后一条真实 user 消息之后的回合整体保留；压缩摘要前缀也保留
//! - 返回前再次修复 tool 配对并去重，保证请求一定合法
//!
//! 字符口径与 Node 一致：长度与切片都按 UTF-16 码元计。切片落在代理对中间时 Node 会
//! 产出孤立代理（`JSON.stringify` 写成 `\udXXX`），Rust 的 `String` 无法表示 ——
//! 这种情况按「丢弃该码元」处理，契约用例不覆盖孤立代理（与 `js` 模块的已知边界一致）。

use serde_json::{Map, Value};

use crate::estimate::estimate_messages_tokens;
use crate::js;
use crate::messages::{
    SHRINK_KEEP_RECENT_UNITS, SHRINK_MAX_CHARS, build_message_units, is_compaction_carrier,
    is_injected_user_message, repair_tool_pairs,
};
use crate::shape::{array_field, non_empty_array, role, string_field};

/// 这几类结果记录的是「改过什么」，收缩掉模型会重复改同一处，必须保留。
const KEEP_TOOL_NAMES: [&str; 3] = ["edit_file", "multi_edit", "write_file"];

/// 可轻量压缩的旧工具输出（`collectOldToolOutputs` 的返回项）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolOutputRef {
    pub call_id: String,
    pub tool: String,
    pub content: String,
}

/// `shrinkToolOutputs` 的可选参数；缺省值与 Node 的默认参数一致。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ShrinkOptions<'a> {
    pub keep_recent_units: Option<usize>,
    pub max_chars: Option<usize>,
    /// callId → 落盘产物相对路径：命中时摘录附 locator，全文可用 read_file 找回。
    pub spilled: Option<&'a std::collections::HashMap<String, String>>,
}

impl ShrinkOptions<'_> {
    fn keep_recent_units(self) -> usize {
        self.keep_recent_units.unwrap_or(SHRINK_KEEP_RECENT_UNITS)
    }

    fn max_chars(self) -> usize {
        self.max_chars.unwrap_or(SHRINK_MAX_CHARS)
    }
}

/// `shrinkToolOutputs` 的返回：`changed=false` 时 `messages` 就是入参本身。
#[derive(Debug, Clone, PartialEq)]
pub struct ShrinkResult {
    pub messages: Vec<Value>,
    pub changed: bool,
}

/// 判断一条 tool 结果是否属于「可以被轻量压缩」的旧输出（改文件的记录必须留着）。
fn is_shrinkable_tool_message(message: &Value, min_chars: usize) -> bool {
    if role(message) != Some("tool") {
        return false;
    }
    if string_field(message, "name").is_some_and(|name| KEEP_TOOL_NAMES.contains(&name)) {
        return false;
    }
    let length = string_field(message, "content").map_or(0, js::utf16_len);
    length > min_chars || non_empty_array(message, "images").is_some()
}

/// 收集可轻量压缩的旧工具输出（供 LLM 摘要档位复用同一选中口径）。
pub fn collect_old_tool_outputs(
    messages: &[Value],
    keep_recent_units: Option<usize>,
    min_chars: Option<usize>,
) -> Vec<ToolOutputRef> {
    let keep_units = keep_recent_units.unwrap_or(SHRINK_KEEP_RECENT_UNITS);
    let min_chars = min_chars.unwrap_or(SHRINK_MAX_CHARS);
    let units = build_message_units(messages);
    let cutoff = units.len().saturating_sub(keep_units);
    let mut refs = Vec::new();
    for unit in units.iter().take(cutoff) {
        for message in unit {
            if !is_shrinkable_tool_message(message, min_chars) {
                continue;
            }
            refs.push(ToolOutputRef {
                call_id: string_field(message, "tool_call_id")
                    .unwrap_or_default()
                    .to_owned(),
                tool: string_field(message, "name").unwrap_or("tool").to_owned(),
                content: string_field(message, "content")
                    .unwrap_or_default()
                    .to_owned(),
            });
        }
    }
    refs
}

/// `String.prototype.slice(start, end)` 的 UTF-16 码元切片。
///
/// 落在代理对中间的半个码元在 JS 里是孤立代理，Rust 无法表示，这里直接跳过。
fn utf16_slice(text: &str, start: usize, end: usize) -> String {
    let mut out = String::new();
    let mut index = 0usize;
    for character in text.chars() {
        if index >= end {
            break;
        }
        let width = character.len_utf16();
        if index >= start && index + width <= end {
            out.push(character);
        }
        index += width;
    }
    out
}

/// 抽头尾保留信息量：头部通常是命令 / 文件开头，尾部通常是报错与结果。
/// 总长（含省略标注）严格不超过 `max_chars`：反复收缩会收敛，不会每次都「再剪一刀」。
fn excerpt_output(text: &str, max_chars: usize) -> String {
    let length = js::utf16_len(text);
    if length <= max_chars {
        return text.to_owned();
    }
    let head = (max_chars as f64 * 0.55).floor() as usize;
    let tail = (max_chars as f64 * 0.35).floor() as usize;
    let omitted = length - head - tail;
    format!(
        "{}\n... [{} chars trimmed] ...\n{}",
        utf16_slice(text, 0, head),
        omitted,
        utf16_slice(text, length - tail, length)
    )
}

/// 第一层轻量压缩（无模型调用）：把旧的工具输出换成头尾摘录，保留结构、时间线与
/// 「读过哪个文件 / 跑过什么命令」的事实，丢掉重复日志与大段文件正文。
///
/// `changed=false` 表示没有可压缩的输出（调用方应直接升级到下一档）。
pub fn shrink_tool_outputs(messages: &[Value], options: ShrinkOptions<'_>) -> ShrinkResult {
    let keep_units = options.keep_recent_units();
    let max_chars = options.max_chars();
    let units = build_message_units(messages);
    let cutoff = units.len().saturating_sub(keep_units);
    let mut changed = false;
    let mut next: Vec<Vec<Value>> = Vec::with_capacity(units.len());
    for (unit_index, unit) in units.iter().enumerate() {
        if unit_index >= cutoff {
            next.push(unit.clone());
            continue;
        }
        let mut shrunk_unit = Vec::with_capacity(unit.len());
        for message in unit {
            if !is_shrinkable_tool_message(message, max_chars) {
                shrunk_unit.push(message.clone());
                continue;
            }
            changed = true;
            let spill_path = options.spilled.and_then(|spilled| {
                string_field(message, "tool_call_id").and_then(|id| spilled.get(id))
            });
            let image_count = array_field(message, "images").map_or(0, Vec::len);
            let document_count = array_field(message, "documents").map_or(0, Vec::len);
            let mut dropped: Vec<String> = Vec::new();
            if let Some(path) = spill_path {
                dropped.push(format!("full text saved to {path}; read it with read_file"));
            }
            if image_count > 0 {
                dropped.push(format!("{image_count} image(s) dropped"));
            }
            if document_count > 0 {
                dropped.push(format!("{document_count} document(s) dropped"));
            }
            let note = if dropped.is_empty() {
                String::new()
            } else {
                format!(" [{}]", dropped.join("; "))
            };
            // 标注算进预算内，保证多次收缩会收敛到 maxChars 以内。
            let content = excerpt_output(
                string_field(message, "content").unwrap_or_default(),
                max_chars.saturating_sub(js::utf16_len(&note)).max(64),
            );
            let mut object: Map<String, Value> =
                message.as_object().cloned().unwrap_or_else(Map::new);
            object.insert(
                "content".to_owned(),
                Value::String(format!("{content}{note}")),
            );
            object.shift_remove("images");
            object.shift_remove("documents");
            shrunk_unit.push(Value::Object(object));
        }
        next.push(shrunk_unit);
    }
    if !changed {
        return ShrinkResult {
            messages: messages.to_vec(),
            changed: false,
        };
    }
    let flat: Vec<Value> = next.into_iter().flatten().collect();
    // 孤儿 tool 消息会被 buildMessageUnits 丢掉；数量对不上就放弃，绝不改坏消息序列。
    if flat.len() != messages.len() {
        return ShrinkResult {
            messages: messages.to_vec(),
            changed: false,
        };
    }
    ShrinkResult {
        messages: flat,
        changed: true,
    }
}

/// 按上下文窗口裁剪历史（↔ `trimMessages`）。
///
/// `max_tokens` 对应 Node 的缺省参数：`None`（`undefined` / 显式 `null`）按 0 扣。
/// `reserved_tokens` 是工具定义等消息之外的固定开销，负数按 0 处理。
pub fn trim_messages(
    messages: &[Value],
    context_window: f64,
    max_tokens: Option<f64>,
    reserved_tokens: f64,
) -> Vec<Value> {
    // `if (!contextWindow || contextWindow <= 0)`：NaN 是 falsy，同样原样返回。
    if context_window.is_nan() || context_window <= 0.0 {
        return messages.to_vec();
    }
    if messages.len() <= 1 {
        return messages.to_vec();
    }

    // 预算 = 上下文窗口 - 预留输出 - 工具定义等固定开销 - 少量余量
    let budget = js::max(
        1024.0,
        context_window - max_tokens.unwrap_or(0.0) - js::max(0.0, reserved_tokens) - 1024.0,
    );
    // 预算内保持原样：任何中段改写都会让上一次请求已经缓存的前缀失效。
    let mut current = messages.to_vec();
    let mut total = estimate_messages_tokens(&current);
    // 超预算时才做轻量压缩：旧工具输出抽头尾，保住时间线与「读过什么」。
    if total > budget {
        let shrunk = shrink_tool_outputs(&current, ShrinkOptions::default());
        if shrunk.changed {
            current = shrunk.messages;
            total = estimate_messages_tokens(&current);
        }
    }
    // 即使在预算内也归一化一次，清掉旧版本可能留下的孤儿 / 重复 tool 消息。
    if total <= budget {
        return repair_tool_pairs(&current);
    }

    let mut system_count = 0;
    while system_count < current.len() && role(&current[system_count]) == Some("system") {
        system_count += 1;
    }
    let systems = &current[..system_count];
    let rest = &current[system_count..];
    let units = build_message_units(rest);
    let costs: Vec<f64> = units
        .iter()
        .map(|unit| estimate_messages_tokens(unit))
        .collect();

    // 压缩摘要是「前面所有历史」的替代，丢了等于整段失忆；原生压缩点同理。
    let mut summary_index: Option<usize> = None;
    for (index, unit) in units.iter().enumerate() {
        if unit.iter().any(is_compaction_carrier) {
            summary_index = Some(index);
        }
    }
    // 最后一个真实用户回合：从它到末尾的所有单元强制保留。
    let mut last_user_index: Option<usize> = None;
    for index in (0..units.len()).rev() {
        if units[index]
            .iter()
            .any(|message| role(message) == Some("user") && !is_injected_user_message(message))
        {
            last_user_index = Some(index);
            break;
        }
    }

    let mut keep = vec![false; units.len()];
    if let Some(last_user) = last_user_index {
        for flag in keep.iter_mut().skip(last_user) {
            *flag = true;
        }
    }
    if let Some(summary) = summary_index {
        keep[summary] = true;
    }

    let mut used = estimate_messages_tokens(systems);
    for (index, flag) in keep.iter().enumerate() {
        if *flag {
            used += costs[index];
        }
    }

    // 从最后一条真实 user 之前继续向前补，直到超出预算。
    let scan_start = match last_user_index {
        Some(index) => index as i64 - 1,
        None => units.len() as i64 - 1,
    };
    let mut index = scan_start;
    while index >= 0 {
        let position = index as usize;
        if keep[position] {
            index -= 1;
            continue;
        }
        if used + costs[position] > budget {
            break;
        }
        keep[position] = true;
        used += costs[position];
        index -= 1;
    }

    let mut result: Vec<Value> = systems.to_vec();
    for (position, unit) in units.into_iter().enumerate() {
        if keep[position] {
            result.extend(unit);
        }
    }
    repair_tool_pairs(&result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn excerpt_keeps_total_length_within_the_cap_in_utf16_units() {
        let text = "中文abc".repeat(400);
        let excerpt = excerpt_output(&text, 1200);
        assert!(js::utf16_len(&excerpt) <= 1200);
        assert!(excerpt.contains("chars trimmed"));
    }

    #[test]
    fn shrink_keeps_recent_units_and_edit_records() {
        let old_output = json!({
            "role": "tool",
            "content": "x".repeat(4000),
            "tool_call_id": "c1",
            "name": "read_file",
        });
        let edit_output = json!({
            "role": "tool",
            "content": "y".repeat(4000),
            "tool_call_id": "c2",
            "name": "edit_file",
        });
        let recent_output = json!({
            "role": "tool",
            "content": "z".repeat(4000),
            "tool_call_id": "c3",
            "name": "read_file",
        });
        let messages = vec![
            json!({"role":"assistant","content":null,"tool_calls":[{"id":"c1","type":"function","function":{"name":"read_file","arguments":"{}"}}]}),
            old_output,
            json!({"role":"assistant","content":null,"tool_calls":[{"id":"c2","type":"function","function":{"name":"edit_file","arguments":"{}"}}]}),
            edit_output,
            json!({"role":"assistant","content":null,"tool_calls":[{"id":"c3","type":"function","function":{"name":"read_file","arguments":"{}"}}]}),
            recent_output,
        ];
        let shrunk = shrink_tool_outputs(&messages, ShrinkOptions::default());
        assert!(shrunk.changed);
        assert!(js::utf16_len(shrunk.messages[1]["content"].as_str().unwrap()) <= 1200);
        assert_eq!(shrunk.messages[3], messages[3]);
        assert_eq!(shrunk.messages[5], messages[5]);
        assert!(shrunk.messages[1].get("images").is_none());
    }

    #[test]
    fn trim_always_keeps_system_prefix() {
        let messages = vec![
            json!({"role":"system","content":"稳定前缀"}),
            json!({"role":"system","content":"Current task plan"}),
            json!({"role":"user","content":"a".repeat(4000)}),
            json!({"role":"user","content":"b".repeat(4000)}),
        ];
        let trimmed = trim_messages(&messages, 2000.0, None, 0.0);
        assert_eq!(trimmed[0], messages[0]);
        assert_eq!(trimmed[1], messages[1]);
        assert_eq!(trimmed.last(), Some(&messages[3]));
    }

    #[test]
    fn zero_or_nan_window_returns_input() {
        let messages = vec![json!({"role":"user","content":"x"})];
        assert_eq!(trim_messages(&messages, 0.0, None, 0.0), messages);
        assert_eq!(trim_messages(&messages, f64::NAN, None, 0.0), messages);
    }
}
