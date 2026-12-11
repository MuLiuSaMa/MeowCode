//! 请求投影：只改「发给模型的这一份」，不动落盘历史与 UI 时间线（↔ `src/agent/request-projection.ts`）。
//!
//! 两个长期被反复计费的点：
//!  - 旧 Anthropic thinking 块：同一 tool-use 回合必须回传，跨轮可以省略；
//!  - 旧用户截图 / 文档：截图当规格时会一直躺在上下文里，每轮重新计费。
//!
//! 「没有变化就原样返回」在 Node 里靠对象引用相等（增量 Responses 链据此判断前缀可续接）；
//! Rust 这边按值返回，调用方用 `==` 判断是否需要重写前缀。

use serde_json::{Map, Value};

use crate::messages::is_injected_user_message;

pub const MAX_USER_IMAGE_MESSAGES_IN_CONTEXT: usize = 3;
pub const KEEP_THINKING_USER_TURNS: usize = 1;
/// 文档（PDF）比图片更贵：扫描件一份就是几 MB base64。只保留最近 3 条带文档的 user 消息。
pub const MAX_USER_DOCUMENT_MESSAGES_IN_CONTEXT: usize = 3;

/// 滞回触发/目标线（字节）：payload 以 base64 字符长度近似。
pub const ATTACHMENT_HYSTERESIS_TRIGGER_BYTES: usize = 8 * 1024 * 1024;
pub const ATTACHMENT_HYSTERESIS_TARGET_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, Clone, Copy, Default)]
pub struct ProjectionOptions {
    pub keep_user_image_messages: Option<i64>,
    pub keep_user_document_messages: Option<i64>,
    pub keep_thinking_user_turns: Option<usize>,
}

fn role_of(message: &Value) -> Option<&str> {
    message.get("role").and_then(Value::as_str)
}

fn attachment_count(message: &Value, field: &str) -> usize {
    message
        .get(field)
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0)
}

fn content_text(message: &Value) -> &str {
    message.get("content").and_then(Value::as_str).unwrap_or("")
}

/// `String#length`：UTF-16 码元数（base64 是 ASCII，等价字符数）。
fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// 从末尾数第 `keep_turns` 个真实 user 消息的下标；没有则 `None`。
fn turn_boundary_index(messages: &[Value], keep_turns: usize) -> Option<usize> {
    let mut remaining = keep_turns.max(1);
    for index in (0..messages.len()).rev() {
        let message = &messages[index];
        if role_of(message) != Some("user") || is_injected_user_message(message) {
            continue;
        }
        remaining -= 1;
        if remaining == 0 {
            return Some(index);
        }
    }
    None
}

fn with_attachment_note(message: &Value, field: &str, note: &str) -> Value {
    let mut next = message.clone();
    if let Value::Object(object) = &mut next {
        // `images: undefined` 在 JSON 里整键消失，键序其余不变。
        object.remove(field);
        // trim 只用来判空：Node 拼的是**原文**（`content.trim() ? `${content}\n${note}` : note`），
        // 正文两端原有的空白会原样留着。
        let content = content_text(message);
        let value = if content.trim().is_empty() {
            note.to_owned()
        } else {
            format!("{}\n{}", content, note)
        };
        object.insert("content".to_owned(), Value::String(value));
    }
    next
}

/// 图片/文档共用的「只保留最近 `keep` 条带附件的 user 消息」投影。
fn project_attachments(
    messages: &[Value],
    keep: i64,
    field: &str,
    note_for: &dyn Fn(usize) -> String,
) -> Vec<Value> {
    // `keep <= 0` 原样返回（Node 的早期守卫）：负数不是「用缺省值」。
    if keep <= 0 {
        return messages.to_vec();
    }
    let keep = keep as usize;
    let mut keep_indexes = Vec::new();
    let mut seen = 0usize;
    for index in (0..messages.len()).rev() {
        let message = &messages[index];
        if role_of(message) != Some("user") || attachment_count(message, field) == 0 {
            continue;
        }
        if seen < keep {
            keep_indexes.push(index);
            seen += 1;
        }
    }
    if keep_indexes.is_empty() {
        return messages.to_vec();
    }
    messages
        .iter()
        .enumerate()
        .map(|(index, message)| {
            if role_of(message) != Some("user")
                || attachment_count(message, field) == 0
                || keep_indexes.contains(&index)
            {
                return message.clone();
            }
            with_attachment_note(message, field, &note_for(attachment_count(message, field)))
        })
        .collect()
}

pub fn project_user_images(messages: &[Value], keep: Option<i64>) -> Vec<Value> {
    let keep = keep.unwrap_or(MAX_USER_IMAGE_MESSAGES_IN_CONTEXT as i64);
    project_attachments(messages, keep, "images", &|count| {
        format!(
            "[{count} image(s) omitted from an earlier message to save context; re-attach if needed]"
        )
    })
}

pub fn project_user_documents(messages: &[Value], keep: Option<i64>) -> Vec<Value> {
    let keep = keep.unwrap_or(MAX_USER_DOCUMENT_MESSAGES_IN_CONTEXT as i64);
    project_attachments(messages, keep, "documents", &|count| {
        format!(
            "[{count} document(s) omitted from an earlier message to save context; read the file again if needed]"
        )
    })
}

/// Anthropic 只保留最近 `keep_turns` 个 user 回合内的 thinking。
pub fn project_anthropic_thinking(messages: &[Value], keep_turns: Option<usize>) -> Vec<Value> {
    let keep_turns = keep_turns.unwrap_or(KEEP_THINKING_USER_TURNS);
    let Some(boundary) = turn_boundary_index(messages, keep_turns) else {
        return messages.to_vec();
    };
    messages
        .iter()
        .enumerate()
        .map(|(index, message)| {
            if index >= boundary
                || role_of(message) != Some("assistant")
                || attachment_count(message, "anthropic_thinking") == 0
            {
                return message.clone();
            }
            let mut next = message.clone();
            if let Value::Object(object) = &mut next {
                object.remove("anthropic_thinking");
            }
            next
        })
        .collect()
}

fn hysteresis_note(field: &str, count: usize) -> String {
    if field == "images" {
        format!(
            "[{count} image(s) omitted from an earlier message to save context; re-attach if needed]"
        )
    } else {
        format!(
            "[{count} document(s) omitted from an earlier message; read the file again if needed]"
        )
    }
}

/// 滞回式附件投影（主路径用）：总量 ≤ 触发线 → 不裁；越过触发线 → 从最旧端裁到目标线。
pub fn project_attachments_hysteresis(
    messages: &[Value],
    field: &str,
    trigger: Option<usize>,
    target: Option<usize>,
) -> Vec<Value> {
    let trigger = trigger.unwrap_or(ATTACHMENT_HYSTERESIS_TRIGGER_BYTES);
    let target = target.unwrap_or(ATTACHMENT_HYSTERESIS_TARGET_BYTES);
    if trigger == 0 || target == 0 || target >= trigger {
        return messages.to_vec();
    }
    // 旧→新的带附件消息（下标 + payload 字节）
    let mut carrier: Vec<(usize, usize)> = Vec::new();
    for (index, message) in messages.iter().enumerate() {
        if role_of(message) != Some("user") || attachment_count(message, field) == 0 {
            continue;
        }
        let bytes: usize = message
            .get(field)
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .map(|item| {
                        item.get("data")
                            .and_then(Value::as_str)
                            .map(utf16_len)
                            .unwrap_or(0)
                    })
                    .sum()
            })
            .unwrap_or(0);
        if bytes > 0 {
            carrier.push((index, bytes));
        }
    }
    let total: usize = carrier.iter().map(|(_, bytes)| *bytes).sum();
    if total <= trigger {
        return messages.to_vec();
    }
    // 前向扫描：只有累计越过触发线才从最旧端裁到目标线，cut 只增不减；
    // `cut < carrier.len() - 1` 保证永远保留最新一条附件（即使它单独超目标线）。
    let mut cut = 0usize;
    let mut kept = 0usize;
    for (_, bytes) in &carrier {
        kept += *bytes;
        if kept <= trigger {
            continue;
        }
        while kept > target && cut < carrier.len() - 1 {
            kept -= carrier[cut].1;
            cut += 1;
        }
    }
    if cut == 0 {
        return messages.to_vec();
    }
    let drop_indexes: Vec<usize> = carrier[..cut].iter().map(|(index, _)| *index).collect();
    messages
        .iter()
        .enumerate()
        .map(|(index, message)| {
            if role_of(message) != Some("user") || !drop_indexes.contains(&index) {
                return message.clone();
            }
            with_attachment_note(
                message,
                field,
                &hysteresis_note(field, attachment_count(message, field)),
            )
        })
        .collect()
}

/// 主路径组合：图片 + 文档滞回投影。thinking 不进主路径（边界每轮移动，等于每轮自爆缓存）。
pub fn project_for_main_path(messages: &[Value]) -> Vec<Value> {
    let projected = project_attachments_hysteresis(messages, "images", None, None);
    project_attachments_hysteresis(&projected, "documents", None, None)
}

/// 压缩保留段里「thinking 从第几条开始继续携带」的切点。
pub fn retained_thinking_boundary(retained: &[Value]) -> usize {
    turn_boundary_index(retained, 1).unwrap_or(0)
}

/// 剥掉 `keep_from` 之前的 thinking（整键移除，不是置 null）。
pub fn strip_thinking_before(messages: &[Value], keep_from: usize) -> Vec<Value> {
    if keep_from == 0 {
        return messages.to_vec();
    }
    messages
        .iter()
        .enumerate()
        .map(|(index, message)| {
            if index >= keep_from
                || role_of(message) != Some("assistant")
                || attachment_count(message, "anthropic_thinking") == 0
            {
                return message.clone();
            }
            let mut next = Map::new();
            for (key, value) in message.as_object().into_iter().flatten() {
                if key == "anthropic_thinking" {
                    continue;
                }
                next.insert(key.clone(), value.clone());
            }
            Value::Object(next)
        })
        .collect()
}

/// 按 provider 协议组合投影；非 Anthropic 协议不碰 thinking。
pub fn project_for_request(
    messages: &[Value],
    protocol: &str,
    options: ProjectionOptions,
) -> Vec<Value> {
    let projected = project_user_images(messages, options.keep_user_image_messages);
    let projected = project_user_documents(&projected, options.keep_user_document_messages);
    if protocol == "anthropic-messages" {
        project_anthropic_thinking(&projected, options.keep_thinking_user_turns)
    } else {
        projected
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn user_with_images(count: usize, size: usize) -> Value {
        let data = "a".repeat(size);
        json!({
            "role": "user",
            "content": "shot",
            "images": (0..count).map(|_| json!({ "data": data })).collect::<Vec<_>>(),
        })
    }

    #[test]
    fn keeps_the_newest_attachment_messages() {
        let messages = vec![
            user_with_images(1, 4),
            user_with_images(1, 4),
            json!({ "role": "assistant", "content": "ok" }),
            user_with_images(1, 4),
            user_with_images(1, 4),
        ];
        let projected = project_user_images(&messages, None);
        assert!(projected[0].get("images").is_none());
        assert_eq!(
            projected[0]["content"],
            "shot
[1 image(s) omitted from an earlier message to save context; re-attach if needed]"
        );
        assert!(projected[1]["images"].is_array());
        assert!(projected[3]["images"].is_array());
    }

    #[test]
    fn hysteresis_keeps_the_newest_payload() {
        let messages = vec![
            user_with_images(1, 60),
            user_with_images(1, 60),
            user_with_images(1, 60),
        ];
        let projected = project_attachments_hysteresis(&messages, "images", Some(100), Some(40));
        assert!(projected[0].get("images").is_none());
        assert!(projected[1].get("images").is_none());
        assert!(projected[2]["images"].is_array());
    }
}
