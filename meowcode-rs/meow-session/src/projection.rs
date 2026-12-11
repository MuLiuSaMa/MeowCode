//! `retainedThinkingBoundary` 的等价物（`src/agent/request-projection.ts` + `context.ts`）。
//!
//! `appendCompactionSummary` 需要它：压缩那一刻要把「保留段里最后一个真实 user 之前」的
//! thinking 一次性判死，切点冻结在 entry 里（`thinkingKeepFromRetained`），之后不再随回合前移。
//! 只搬这一条链路——读侧那一堆投影（`effectiveMessages` / `recentKeptMessages`）属于 `meow-store`
//! 与后续批次。

use crate::error::SessionError;
use crate::json::{JsString, JsValue};

/// `turnBoundaryIndex(messages, keepTurns)`：从末尾数第 `keepTurns` 个真实 user 消息的下标。
fn turn_boundary_index(messages: &[JsValue], keep_turns: f64) -> Result<i64, SessionError> {
    let mut remaining = keep_turns.floor().max(1.0) as i64;
    for index in (0..messages.len()).rev() {
        let message = &messages[index];
        if !is_user_message(message)? || is_injected_user_message(message)? {
            continue;
        }
        remaining -= 1;
        if remaining == 0 {
            return Ok(index as i64);
        }
    }
    Ok(-1)
}

/// `retainedThinkingBoundary(retained)`：切点永远 `>= 0`（没有真实 user 时是 0，即什么都不剥）。
pub fn retained_thinking_boundary(retained: &[JsValue]) -> Result<usize, SessionError> {
    let boundary = turn_boundary_index(retained, 1.0)?;
    Ok(if boundary > 0 { boundary as usize } else { 0 })
}

/// `message.role === "user"`。读 `null` / `undefined` 的属性在 Node 里抛 TypeError。
fn is_user_message(message: &JsValue) -> Result<bool, SessionError> {
    match message {
        JsValue::Null => Err(SessionError::TypeError(
            "Cannot read properties of null (reading 'role')".to_owned(),
        )),
        JsValue::Undefined => Err(SessionError::TypeError(
            "Cannot read properties of undefined (reading 'role')".to_owned(),
        )),
        JsValue::Object(object) => Ok(matches!(
            object.get("role"),
            Some(JsValue::String(role)) if same_text(role, "user")
        )),
        // 原始值读属性得到 undefined
        _ => Ok(false),
    }
}

/// `isInjectedUserMessage`：宿主注入的 user 消息不能当成「最后一条真实用户消息」。
fn is_injected_user_message(message: &JsValue) -> Result<bool, SessionError> {
    if !is_user_message(message)? {
        return Ok(false);
    }
    let Some(JsValue::String(content)) = message.get("content") else {
        // typeof content !== "string"
        return Ok(false);
    };
    Ok(INJECTED_PREFIXES
        .iter()
        .any(|prefix| content.starts_with(prefix)))
}

const INJECTED_PREFIXES: [&str; 6] = [
    // isCompactionSummaryMessage：压缩载体
    "Earlier conversation summary:",
    "Runtime context:",
    // prepareNextTurn 的轮间注入
    "[plan]",
    "[workflow]",
    "[context]",
    "The user referenced these workspace files with @mentions.",
];

/// 读属性：`null` / `undefined` 抛 TypeError，对象取值，其余原始值得到 `undefined`。
pub(crate) fn read_property(value: &JsValue, key: &str) -> Result<JsValue, SessionError> {
    match value {
        JsValue::Null => Err(SessionError::TypeError(format!(
            "Cannot read properties of null (reading '{key}')"
        ))),
        JsValue::Undefined => Err(SessionError::TypeError(format!(
            "Cannot read properties of undefined (reading '{key}')"
        ))),
        JsValue::Object(object) => Ok(object.get(key).cloned().unwrap_or(JsValue::Undefined)),
        _ => Ok(JsValue::Undefined),
    }
}

/// 给测试与内部用的便利：把 UTF-16 串和 `&str` 比。
pub(crate) fn same_text(value: &JsString, text: &str) -> bool {
    value.to_utf8().as_deref() == Some(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json::JsValue;

    fn user(content: &str) -> JsValue {
        JsValue::parse(&format!(
            "{{\"role\":\"user\",\"content\":{}}}",
            JsValue::from(content).stringify().unwrap()
        ))
        .unwrap()
    }

    fn assistant(content: &str) -> JsValue {
        JsValue::parse(&format!(
            "{{\"role\":\"assistant\",\"content\":{}}}",
            JsValue::from(content).stringify().unwrap()
        ))
        .unwrap()
    }

    #[test]
    fn boundary_is_the_last_real_user_message() {
        let messages = vec![
            user("第一句"),
            assistant("回一句"),
            user("[plan] 注入的"),
            assistant("再回一句"),
        ];
        // 最后一条真实 user 在下标 0（注入的那条不算），边界 0 = 什么都不剥
        assert_eq!(retained_thinking_boundary(&messages).unwrap(), 0);

        let messages = vec![user("第一句"), assistant("回一句"), user("第二句")];
        assert_eq!(retained_thinking_boundary(&messages).unwrap(), 2);
    }

    #[test]
    fn boundary_is_zero_without_any_user_message() {
        assert_eq!(retained_thinking_boundary(&[]).unwrap(), 0);
        assert_eq!(
            retained_thinking_boundary(&[assistant("只有助手")]).unwrap(),
            0
        );
    }

    #[test]
    fn non_string_content_is_never_injected() {
        // content 是数组（多模态）：不是注入消息，可以当真实 user
        let message =
            JsValue::parse("{\"role\":\"user\",\"content\":[{\"type\":\"text\"}]}").unwrap();
        assert!(!is_injected_user_message(&message).unwrap());
    }

    #[test]
    fn reading_a_null_message_throws_like_javascript() {
        let error = retained_thinking_boundary(&[JsValue::Null]).unwrap_err();
        assert_eq!(
            error.to_string(),
            "TypeError: Cannot read properties of null (reading 'role')"
        );
    }
}
