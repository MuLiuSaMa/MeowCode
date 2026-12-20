//! 回合内的会话落盘（对齐 `runtime.ts` 的 `runPrompt` / `recordUsage` / `persistTurnMetrics`）。
//!
//! 每条入口对应 Node 的一个 `append*` 调用，键序 = Node 对象字面量的键序（会话文件是
//! `JSON.stringify` 的产物，键序就是磁盘契约）。条目 id / 时间戳来自 `SessionStore` 注入的
//! [`meow_session::StoreEnv`]，所以契约测试可以逐字节比对整份会话文件。

use meow_session::json::{JsObject, JsString, JsValue};
use serde_json::Value;

/// `JSON.parse(JSON.stringify(value))`：serde_json 的数字写法会被这一层按 JS 规则重写。
fn js_value(value: &Value) -> JsValue {
    JsValue::parse(&value.to_string()).unwrap_or(JsValue::Null)
}
use meow_session::{SessionError, SessionStore};

/// `appendTurnStart` 的入参（`queueId` 与 `text` 二选一，与 Node 的展开一致）。
pub struct TurnStartInput<'a> {
    pub turn_id: &'a str,
    pub text: Option<&'a str>,
    pub queued_id: Option<&'a str>,
    pub provider_id: &'a str,
    pub model: &'a str,
    pub approval_mode: &'a str,
}

/// `writeTurnCheckpoint` 的返回值。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckpointOut {
    pub id: String,
    pub has_snapshot: bool,
    pub label: Option<String>,
}

/// 一个回合的写句柄。
pub struct SessionLog<'a> {
    store: &'a mut SessionStore,
}

impl<'a> SessionLog<'a> {
    pub fn new(store: &'a mut SessionStore) -> Self {
        Self { store }
    }

    pub fn store(&self) -> &SessionStore {
        self.store
    }

    pub fn store_mut(&mut self) -> &mut SessionStore {
        self.store
    }

    /// `writeTurnCheckpoint`：`label` 是折叠空白后的前 40 个 UTF-16 码元（空则不带）。
    pub fn checkpoint(&mut self, turn_id: &str, text: &str) -> Result<CheckpointOut, SessionError> {
        let label = checkpoint_label(text);
        let mut input = JsObject::new();
        input.set("auto", JsValue::from(true));
        input.set("turnId", JsValue::from(turn_id));
        if let Some(label) = label.as_deref() {
            input.set("label", JsValue::from(label));
        }
        input.set("fileChanges", JsValue::array(Vec::new()));
        let checkpoint = self
            .store
            .append_checkpoint(&JsValue::object(input), None)?;
        let id = checkpoint
            .get("id")
            .and_then(JsValue::as_string)
            .and_then(JsString::to_utf8)
            .unwrap_or_default();
        let has_snapshot = checkpoint
            .get("hasSnapshot")
            .map(JsValue::is_truthy)
            .unwrap_or(false);
        Ok(CheckpointOut {
            id,
            has_snapshot,
            label,
        })
    }

    pub fn turn_start(&mut self, input: &TurnStartInput<'_>) -> Result<(), SessionError> {
        let mut object = JsObject::new();
        object.set("turnId", JsValue::from(input.turn_id));
        if let Some(text) = input.text {
            object.set("text", JsValue::from(text));
        }
        if let Some(queued_id) = input.queued_id {
            object.set("queueId", JsValue::from(queued_id));
        }
        object.set("providerId", JsValue::from(input.provider_id));
        object.set("model", JsValue::from(input.model));
        object.set("approvalMode", JsValue::from(input.approval_mode));
        self.store.append_turn_start(&JsValue::object(object))?;
        Ok(())
    }

    pub fn user_message(&mut self, text: &str) -> Result<(), SessionError> {
        self.user_message_with(text, &[], &[])
    }

    /// 带附件的用户消息：键序是 `role` → `content` → `images` → `documents`，空数组不写键
    /// （Node 的 `...(images?.length ? { images } : {})`）。
    pub fn user_message_with(
        &mut self,
        text: &str,
        images: &[Value],
        documents: &[Value],
    ) -> Result<(), SessionError> {
        let mut message = JsObject::new();
        message.set("role", JsValue::from("user"));
        message.set("content", JsValue::from(text));
        if !images.is_empty() {
            message.set("images", js_value(&Value::Array(images.to_vec())));
        }
        if !documents.is_empty() {
            message.set("documents", js_value(&Value::Array(documents.to_vec())));
        }
        self.store.append_message(&JsValue::object(message))?;
        Ok(())
    }

    /// 落一条 assistant 消息（含 `tool_calls` / `reasoning` / `thinkingMs`，由调用方给全）。
    pub fn assistant_message(&mut self, message: &JsValue) -> Result<(), SessionError> {
        self.store.append_message(message)?;
        Ok(())
    }

    pub fn tool_call_started(
        &mut self,
        turn_id: &str,
        call_id: &str,
        tool: &str,
        input: &JsValue,
    ) -> Result<(), SessionError> {
        let mut object = JsObject::new();
        object.set("turnId", JsValue::from(turn_id));
        object.set("callId", JsValue::from(call_id));
        object.set("tool", JsValue::from(tool));
        object.set("input", input.clone());
        self.store
            .append_tool_call_started(&JsValue::object(object))?;
        Ok(())
    }

    pub fn tool_message(
        &mut self,
        content: &str,
        call_id: &str,
        name: &str,
    ) -> Result<(), SessionError> {
        self.tool_message_with(content, call_id, name, &[], &[], &[])
    }

    /// 带附件的工具消息：键序 `role → content → tool_call_id → name → images → videos`
    /// （Node 的 `runtime.ts:5998-6006` 用展开追加，空数组不写键）。
    pub fn tool_message_with(
        &mut self,
        content: &str,
        call_id: &str,
        name: &str,
        images: &[Value],
        documents: &[Value],
        videos: &[Value],
    ) -> Result<(), SessionError> {
        let mut message = JsObject::new();
        message.set("role", JsValue::from("tool"));
        message.set("content", JsValue::from(content));
        message.set("tool_call_id", JsValue::from(call_id));
        message.set("name", JsValue::from(name));
        if !images.is_empty() {
            message.set("images", js_value(&Value::Array(images.to_vec())));
        }
        if !documents.is_empty() {
            message.set("documents", js_value(&Value::Array(documents.to_vec())));
        }
        if !videos.is_empty() {
            message.set("videos", js_value(&Value::Array(videos.to_vec())));
        }
        self.store.append_message(&JsValue::object(message))?;
        Ok(())
    }

    /// `appendUsage`：键序见 `runtime.ts:5201` 的 `recordUsage`。
    pub fn usage(&mut self, usage: &JsValue) -> Result<(), SessionError> {
        self.store.append_usage(usage)?;
        Ok(())
    }

    /// `appendMetrics`：`responseMs` / `firstTokenMs` / `tokensPerSecond` / `turnId` / `status`。
    pub fn metrics(&mut self, metrics: &JsValue) -> Result<(), SessionError> {
        self.store.append_metrics(metrics)?;
        Ok(())
    }

    pub fn turn_end(
        &mut self,
        turn_id: &str,
        status: &str,
        error: Option<&str>,
    ) -> Result<(), SessionError> {
        let mut object = JsObject::new();
        object.set("turnId", JsValue::from(turn_id));
        object.set("status", JsValue::from(status));
        if let Some(error) = error {
            object.set("error", JsValue::from(error));
        }
        self.store.append_turn_end(&JsValue::object(object))?;
        Ok(())
    }

    /// `appendApprovalRequested`：`{ turnId, callId, tool, input, diff?, risk? }`。
    pub fn approval_requested(
        &mut self,
        turn_id: &str,
        call_id: &str,
        tool: &str,
        input: &JsValue,
        diff: Option<&str>,
        risk: Option<&meow_approval::CommandRisk>,
    ) -> Result<(), SessionError> {
        let mut object = JsObject::new();
        object.set("turnId", JsValue::from(turn_id));
        object.set("callId", JsValue::from(call_id));
        object.set("tool", JsValue::from(tool));
        object.set("input", input.clone());
        if let Some(diff) = diff {
            object.set("diff", JsValue::from(diff));
        }
        if let Some(risk) = risk {
            let value = serde_json::to_value(crate::approval::event_risk(risk))
                .ok()
                .and_then(|value| JsValue::parse(&value.to_string()).ok());
            if let Some(value) = value {
                object.set("risk", value);
            }
        }
        self.store
            .append_approval_requested(&JsValue::object(object))?;
        Ok(())
    }

    /// `appendApproval`：`{ callId, tool, input, approved, turnId, reason? }`。
    pub fn approval(
        &mut self,
        call_id: &str,
        tool: &str,
        input: &JsValue,
        approved: bool,
        turn_id: &str,
        reason: Option<&str>,
    ) -> Result<(), SessionError> {
        let mut options = JsObject::new();
        options.set("turnId", JsValue::from(turn_id));
        if let Some(reason) = reason {
            options.set("reason", JsValue::from(reason));
        }
        self.store.append_approval(
            call_id.to_owned(),
            tool.to_owned(),
            input,
            approved,
            &JsValue::object(options),
        )?;
        Ok(())
    }

    /// `appendFileChange`：`{ path, operation, diff }`。
    pub fn file_change(
        &mut self,
        path: &str,
        operation: &str,
        diff: &str,
    ) -> Result<(), SessionError> {
        self.store.append_file_change(path, operation, diff)?;
        Ok(())
    }

    pub fn flush(&mut self) -> Result<(), SessionError> {
        self.store.flush()
    }
}

/// `text.replace(/\s+/g, " ").trim().slice(0, 40)`：空白折叠后按 UTF-16 码元截断。
///
/// 返回 `None` 表示标签为空（Node 的 `label ? { label } : {}` 就不写这个键）。
pub fn checkpoint_label(text: &str) -> Option<String> {
    let mut collapsed = String::new();
    let mut in_space = false;
    for character in text.chars() {
        if is_js_whitespace(character) {
            in_space = true;
            continue;
        }
        if in_space && !collapsed.is_empty() {
            collapsed.push(' ');
        }
        in_space = false;
        collapsed.push(character);
    }
    // trim：上面的循环已经把首尾空白挡掉了，但尾部可能留下 " "（不会：只有遇到非空白才 push）
    if collapsed.is_empty() {
        return None;
    }
    let units: Vec<u16> = collapsed.encode_utf16().collect();
    let label = JsString::new(units).slice_to(40).to_string_lossy();
    if label.is_empty() { None } else { Some(label) }
}

/// JavaScript 的 `\s`（与 Rust 的 `char::is_whitespace` 不完全重合）。
fn is_js_whitespace(character: char) -> bool {
    matches!(
        character,
        '\t' | '\n' | '\u{000B}' | '\u{000C}' | '\r' | ' ' | '\u{00A0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200A}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202F}'
                | '\u{205F}'
                | '\u{3000}'
                | '\u{FEFF}'
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn label_collapses_whitespace_and_truncates_utf16() {
        assert_eq!(
            checkpoint_label("  read   a.txt \n").as_deref(),
            Some("read a.txt")
        );
        assert_eq!(checkpoint_label("\n\t "), None);
        let long = "读".repeat(50);
        assert_eq!(checkpoint_label(&long).unwrap().chars().count(), 40);
        // 40 个 UTF-16 码元 = 20 个 CJK 字符？不：CJK 是 1 个码元，所以 40 个字符
        assert_eq!(checkpoint_label(&long).unwrap(), "读".repeat(40));
    }
}
