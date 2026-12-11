//! 工具纪要（第二层压缩，↔ `compaction.ts:373` 的 `summarizeToolOutputs`）。
//!
//! 只把「旧工具输出」交给辅助模型压成短纪要，用户与助手的对话正文逐字保留：
//! 模型仍然知道每个文件/命令的结果，但不再为几万行日志付费。挑选、拼装、解析三段
//! 纯函数在 `meow-context::compaction`（已逐字节对齐），这里只补模型调用与落账。

use meow_protocol::TokenUsage;
use meow_session::json::JsValue;
use serde_json::{Value, json};

use crate::compaction_hook;
use crate::session_log::SessionLog;
use crate::turn::TurnHost;

/// 本地压缩连续失败这么多次就熔断（`runtime.ts:725` 的 `COMPACTION_FAILURE_LIMIT`）。
pub const COMPACTION_FAILURE_LIMIT: u8 = 3;

/// 一次纪要请求的结果。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DigestOutcome {
    /// callId → 纪要（保持模型回复里的出现顺序）。
    pub digests: Vec<(String, String)>,
    pub usage: Option<TokenUsage>,
}

/// 把旧工具输出交给辅助模型做纪要（`summarizeToolOutputs`）。
///
/// 失败（网络 / 解析为空）返回 `Err`，调用方降级到全量压缩；中止直接上抛。
pub async fn summarize(
    host: &mut dyn TurnHost,
    log: &mut SessionLog<'_>,
    provider: &Value,
    outputs: &[meow_context::ToolOutputRef],
) -> Result<DigestOutcome, String> {
    let call_ids: Vec<String> = outputs
        .iter()
        .map(|output| output.call_id.clone())
        .collect();
    let selected = meow_context::select_tool_digest_outputs(
        outputs,
        compaction_hook::provider_context_window(provider),
    );
    if selected.is_empty() {
        return Ok(DigestOutcome::default());
    }
    let items = meow_context::build_tool_digest_items(&selected);
    let max_tokens = meow_context::tool_digest_max_tokens(
        provider.get("maxTokens").map(meow_context::js::to_number),
    );
    let utility = compaction_hook::utility_provider(provider, max_tokens);
    let messages = vec![
        json!({ "role": "system", "content": meow_context::TOOL_DIGEST_SYSTEM_PROMPT }),
        json!({ "role": "user", "content": items }),
    ];
    let client = host.client();
    let outcome = compaction_hook::send_utility_request(&client, &utility, &messages, &[])
        .await
        .map_err(|error| error.to_string())?;
    if let Some(usage) = outcome.usage.as_ref() {
        // 纪要请求算压缩开销：`source: "compaction"`（`runtime.ts:7530`）。
        let entry = compaction_hook::utility_usage_entry(
            usage,
            None,
            provider
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default(),
            provider
                .get("model")
                .and_then(Value::as_str)
                .unwrap_or_default(),
        );
        log.usage(&entry).map_err(|error| error.to_string())?;
        let _ = log.flush();
    }
    let text = outcome.message.content.clone().unwrap_or_default();
    Ok(DigestOutcome {
        digests: meow_context::parse_tool_digests(&text, &call_ids),
        usage: outcome.usage,
    })
}

/// 把纪要写回工具消息（`messages.map(...)`）：`[summarized] <digest>`，图片一并丢掉。
pub fn apply_digests(messages: &[Value], digests: &[(String, String)]) -> Vec<Value> {
    messages
        .iter()
        .map(|message| {
            if message.get("role").and_then(Value::as_str) != Some("tool") {
                return message.clone();
            }
            let Some(call_id) = message.get("tool_call_id").and_then(Value::as_str) else {
                return message.clone();
            };
            let Some((_, digest)) = digests.iter().find(|(id, _)| id == call_id) else {
                return message.clone();
            };
            let mut next = message.clone();
            if let Value::Object(object) = &mut next {
                object.insert(
                    "content".to_owned(),
                    Value::String(format!("[summarized] {digest}")),
                );
                object.shift_remove("images");
            }
            next
        })
        .collect()
}

/// 纪要落账（`appendToolDigests`）：只登记真正写进消息的那几条。
pub fn persist_digests(
    log: &mut SessionLog<'_>,
    digests: &[(String, String)],
) -> Result<(), String> {
    let items: Vec<JsValue> = digests
        .iter()
        .map(|(call_id, digest)| {
            let mut object = meow_session::json::JsObject::new();
            object.set("callId", JsValue::from(call_id.as_str()));
            object.set("digest", JsValue::from(digest.as_str()));
            JsValue::Object(object)
        })
        .collect();
    log.store_mut()
        .append_tool_digests(&JsValue::Array(items))
        .map_err(|error| error.to_string())?;
    let _ = log.flush();
    Ok(())
}
