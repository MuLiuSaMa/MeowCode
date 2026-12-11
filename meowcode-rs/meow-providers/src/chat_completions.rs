//! OpenAI Chat Completions 的入站解析：SSE 分块 → 结果。
//!
//! 与 `src/agent/provider.ts` 的 `streamChatCompletions` 逐条对齐。只算最终结果，不复刻
//! 回调副作用（`onDelta` / `onThinking` / `onToolCall` / `onUsage` 只影响界面与超时预算）。
//!
//! 用量推导是这里最容易漂移的部分（`exclusivePrompt` 判定与 `boundedCached` /
//! `boundedWrite` 夹取），所以单独成函数并对着录制验证。

use std::collections::BTreeMap;

use meow_protocol::{AssistantMessage, StreamOutcome, TokenUsage, ToolCall, ToolCallFunction};
use meow_store::js::trim_js;
use serde_json::Value;

use crate::{ReplayError, coalesce, hostname_of, number, truthy_str};

/// 给定 SSE 分块（按网络边界切开的原始字节），产出与 Node 端相同的结果。
///
/// 分块边界对结果没有影响：Node 用 `TextDecoder({stream:true})` 增量解码，这里把字节拼起来
/// 一次解码——多字节字符被边界切开时两者结果相同。边界本身是录制契约的一部分（Rust 侧按同样
/// 切分回放），但不影响解析结果。
pub fn replay(chunks: &[Vec<u8>]) -> Result<StreamOutcome, ReplayError> {
    let mut bytes: Vec<u8> = Vec::new();
    for chunk in chunks {
        bytes.extend_from_slice(chunk);
    }
    let text = String::from_utf8_lossy(&bytes);

    let mut content: Vec<String> = Vec::new();
    let mut reasoning: Vec<String> = Vec::new();
    let mut tool_calls: BTreeMap<i64, ToolCall> = BTreeMap::new();
    let mut usage: Option<TokenUsage> = None;
    let mut finish_reason: Option<String> = None;
    let mut saw_done = false;

    for line in text
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
    {
        let trimmed = trim_js(line);
        if !trimmed.starts_with("data:") {
            continue;
        }
        let data = trim_js(&trimmed["data:".len()..]);
        if data == "[DONE]" {
            // Node 端 `readSseFrames` 收到 `[DONE]` 就 cancel 并 return：后面的行不再处理
            saw_done = true;
            break;
        }
        // `parseJson`：解析失败当没有这一帧（不是错误）
        let Ok(parsed) = serde_json::from_str::<Value>(data) else {
            continue;
        };
        if let Some(message) =
            truthy_str(parsed.get("error").and_then(|error| error.get("message")))
        {
            return Err(ReplayError::Provider(message.to_owned()));
        }
        if let Some(raw) = parsed.get("usage").filter(|value| !value.is_null()) {
            usage = Some(derive_usage(raw));
        }
        let Some(choice) = parsed
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|choices| choices.first())
        else {
            continue;
        };
        // `if (choice?.finish_reason)`：空串是假值，不覆盖
        if let Some(reason) = truthy_str(choice.get("finish_reason")) {
            finish_reason = Some(reason.to_owned());
        }
        let Some(delta) = choice.get("delta") else {
            continue;
        };
        // `delta?.reasoning_content ?? delta?.reasoning`
        let thinking = truthy_str(delta.get("reasoning_content"))
            .or_else(|| truthy_str(delta.get("reasoning")));
        if let Some(thinking) = thinking {
            reasoning.push(thinking.to_owned());
        }
        if let Some(text) = truthy_str(delta.get("content")) {
            content.push(text.to_owned());
        }
        for partial in delta
            .get("tool_calls")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default()
        {
            let index = number(partial.get("index")).unwrap_or(0.0) as i64;
            let current = tool_calls.entry(index).or_insert_with(|| ToolCall {
                id: String::new(),
                kind: "function".to_owned(),
                function: ToolCallFunction {
                    name: String::new(),
                    arguments: String::new(),
                },
            });
            if let Some(id) = truthy_str(partial.get("id")) {
                current.id = id.to_owned();
            }
            let function = partial.get("function");
            if let Some(name) = truthy_str(function.and_then(|f| f.get("name"))) {
                current.function.name = name.to_owned();
            }
            if let Some(arguments) = truthy_str(function.and_then(|f| f.get("arguments"))) {
                current.function.arguments.push_str(arguments);
            }
        }
    }

    if !saw_done && finish_reason.is_none() {
        return Err(ReplayError::Incomplete);
    }

    let text = content.concat();
    let reasoning_text = reasoning.concat();
    let calls: Vec<ToolCall> = tool_calls.into_values().collect();
    let message = if calls.is_empty() {
        AssistantMessage {
            role: "assistant".to_owned(),
            content: Some(text),
            reasoning: (!reasoning_text.is_empty()).then_some(reasoning_text),
            anthropic_thinking: None,
            tool_calls: None,
        }
    } else {
        AssistantMessage {
            role: "assistant".to_owned(),
            // 有工具调用时 `content: text || null`：空串变 null
            content: (!text.is_empty()).then_some(text),
            reasoning: (!reasoning_text.is_empty()).then_some(reasoning_text),
            anthropic_thinking: None,
            tool_calls: Some(calls),
        }
    };
    Ok(StreamOutcome {
        message,
        usage,
        finish_reason,
        response_id: None,
    })
}

/// `parsed.usage` → `TokenUsage`。
///
/// 三处容易错的地方：
/// - `cachedTokens` 是一串 `??`，最后一环是 `prompt_tokens - prompt_cache_miss_tokens`；
/// - `exclusivePrompt`：顶层 Anthropic 形状字段可能是「独占输入」，只有直接缓存字段、
///   无嵌套/DeepSeek 命中字段、且 total 明确把缓存加在 prompt+completion 之上时才算；
/// - 夹取：非独占口径下 `cached` 夹到 `prompt_tokens`、`write` 夹到 `prompt - cached`，
///   否则聚合代理报出 `cached > prompt` 会让命中率超过 100%。
pub fn derive_usage(raw: &Value) -> TokenUsage {
    let details = raw.get("prompt_tokens_details");
    let input_details = raw.get("input_tokens_details");
    let detail = |object: Option<&Value>, key: &str| number(object.and_then(|o| o.get(key)));

    let prompt_tokens = number(raw.get("prompt_tokens"));
    let completion_tokens = number(raw.get("completion_tokens"));
    let total_tokens = number(raw.get("total_tokens"));
    let direct_read = number(raw.get("cache_read_input_tokens"));
    let direct_write = number(raw.get("cache_creation_input_tokens"));
    let hit = number(raw.get("prompt_cache_hit_tokens"));
    let cached_top = number(raw.get("cached_tokens"));
    let miss = number(raw.get("prompt_cache_miss_tokens"));

    let cached_tokens = coalesce(&[
        detail(details, "cached_tokens"),
        detail(details, "cache_read_input_tokens"),
        detail(input_details, "cached_tokens"),
        hit,
        cached_top,
        direct_read,
        match (prompt_tokens, miss) {
            (Some(prompt), Some(miss)) => Some((prompt - miss).max(0.0)),
            _ => None,
        },
    ]);
    let cache_write_tokens =
        coalesce(&[direct_write, detail(details, "cache_creation_input_tokens")]);
    let nested_cached = coalesce(&[
        detail(details, "cached_tokens"),
        detail(details, "cache_read_input_tokens"),
        detail(input_details, "cached_tokens"),
    ]);

    let exclusive_prompt = match (prompt_tokens, direct_read) {
        (Some(prompt), Some(read)) => {
            nested_cached.is_none()
                && hit.is_none()
                && cached_top.is_none()
                && (read > prompt
                    || total_tokens.is_some_and(|total| {
                        let completion = completion_tokens.unwrap_or(0.0);
                        let write = direct_write.unwrap_or(0.0);
                        total == prompt + completion + read
                            || total == prompt + completion + read + write
                    }))
        }
        _ => false,
    };

    let bounded_cached = match (exclusive_prompt, prompt_tokens, cached_tokens) {
        (false, Some(prompt), Some(cached)) => Some(cached.min(prompt)),
        _ => cached_tokens,
    };
    let bounded_write = match (exclusive_prompt, prompt_tokens, cache_write_tokens) {
        (false, Some(prompt), Some(write)) => {
            Some(write.min((prompt - bounded_cached.unwrap_or(0.0)).max(0.0)))
        }
        _ => cache_write_tokens,
    };

    TokenUsage {
        input_tokens: to_count(if exclusive_prompt {
            prompt_tokens
                .map(|prompt| prompt + direct_read.unwrap_or(0.0) + direct_write.unwrap_or(0.0))
        } else {
            prompt_tokens
        }),
        uncached_input_tokens: to_count(prompt_tokens.map(|prompt| {
            if exclusive_prompt {
                prompt
            } else {
                (prompt - bounded_cached.unwrap_or(0.0) - bounded_write.unwrap_or(0.0)).max(0.0)
            }
        })),
        output_tokens: to_count(completion_tokens),
        cache_read_tokens: to_count(bounded_cached),
        cache_write_tokens: to_count(bounded_write),
    }
}

/// token 数按定义是非负整数：截断小数、负数夹到 0（服务商报错时 Node 会原样输出，这里不追）。
fn to_count(value: Option<f64>) -> Option<u32> {
    value.map(|number| number.max(0.0) as u32)
}

/// 透传路径要剥掉的五个字段：回放层的落盘引用与存档展示字段，chat completions 不回传。
/// 其余键**保持原顺序**（`serde_json` 开了 `preserve_order`）。
const STRIPPED_MESSAGE_KEYS: [&str; 5] = [
    "imageRefs",
    "documentRefs",
    "reasoning",
    "thinkingMs",
    "anthropic_thinking",
];

const COMPACTION_PREFIX: &str = "[Earlier conversation history was compacted by the provider. Treat the following as context, not as a new request.]\n";

/// `supportsChatPromptCacheKey`：只有官方 OpenAI 端点才发 `prompt_cache_key`。
/// 第三方网关的分片规则不可证伪，不冒险。
pub fn supports_chat_prompt_cache_key(provider: &Value) -> bool {
    let protocol = provider
        .get("protocol")
        .and_then(Value::as_str)
        .unwrap_or("openai-chat-completions");
    if protocol != "openai-chat-completions" {
        return false;
    }
    hostname_of(
        provider
            .get("baseUrl")
            .and_then(Value::as_str)
            .unwrap_or_default(),
    ) == "api.openai.com"
}

fn document_note(documents: &[Value]) -> String {
    let names = documents
        .iter()
        .map(|document| {
            // `d.name || d.mimeType`：空串也回落到 mimeType
            document
                .get("name")
                .and_then(Value::as_str)
                .filter(|name| !name.is_empty())
                .or_else(|| document.get("mimeType").and_then(Value::as_str))
                .unwrap_or_default()
        })
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "[{} document(s) not sent: this endpoint does not accept file blocks ({names}). The extracted text is in the message above.]",
        documents.len()
    )
}

fn image_block(image: &Value) -> Value {
    let mime = image
        .get("mimeType")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let data = image
        .get("data")
        .and_then(Value::as_str)
        .unwrap_or_default();
    serde_json::json!({
        "type": "image_url",
        "image_url": { "url": format!("data:{mime};base64,{data}") },
    })
}

fn non_empty_array<'a>(message: &'a Value, key: &str) -> &'a [Value] {
    message
        .get(key)
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
}

fn passthrough(message: &Value) -> Value {
    let Some(map) = message.as_object() else {
        return message.clone();
    };
    let mut out = serde_json::Map::new();
    for (key, value) in map {
        if STRIPPED_MESSAGE_KEYS.contains(&key.as_str()) {
            continue;
        }
        out.insert(key.clone(), value.clone());
    }
    Value::Object(out)
}

/// `toChatCompletionMessages`：把内部消息形状转成 chat completions 的线上形状。
pub fn to_wire_messages(messages: &[Value]) -> Vec<Value> {
    messages
        .iter()
        .map(|message| {
            let role = message
                .get("role")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let images = non_empty_array(message, "images");
            let documents = non_empty_array(message, "documents");

            // 原生压缩的加密 item 只对 Responses 有效：降级成一段说明
            if role == "native_compaction" {
                let content = message
                    .get("content")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                return serde_json::json!({
                    "role": "user",
                    "content": format!("{COMPACTION_PREFIX}{content}"),
                });
            }

            if role == "user" && (!images.is_empty() || !documents.is_empty()) {
                let note = if documents.is_empty() {
                    String::new()
                } else {
                    document_note(documents)
                };
                let text = [
                    message
                        .get("content")
                        .and_then(Value::as_str)
                        .unwrap_or_default(),
                    note.as_str(),
                ]
                .into_iter()
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>()
                .join("\n");
                let mut blocks = Vec::new();
                if !text.is_empty() {
                    blocks.push(serde_json::json!({ "type": "text", "text": text }));
                }
                blocks.extend(images.iter().map(image_block));
                return serde_json::json!({ "role": "user", "content": blocks });
            }

            if role != "tool" || (images.is_empty() && documents.is_empty()) {
                return passthrough(message);
            }

            let note = if documents.is_empty() {
                String::new()
            } else {
                document_note(documents)
            };
            let text = [
                message
                    .get("content")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
                note.as_str(),
            ]
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join("\n");
            let tool_call_id = message.get("tool_call_id").cloned().unwrap_or(Value::Null);
            let name = message.get("name").and_then(Value::as_str);
            let mut out = serde_json::Map::new();
            out.insert("role".to_owned(), Value::String("tool".to_owned()));
            out.insert("tool_call_id".to_owned(), tool_call_id);
            if let Some(name) = name {
                out.insert("name".to_owned(), Value::String(name.to_owned()));
            }
            if images.is_empty() {
                // 只有文档、没有图片：退回普通字符串 content，不让网关看到数组
                out.insert("content".to_owned(), Value::String(text));
            } else {
                let mut blocks = vec![serde_json::json!({ "type": "text", "text": text })];
                blocks.extend(images.iter().map(image_block));
                out.insert("content".to_owned(), Value::Array(blocks));
            }
            Value::Object(out)
        })
        .collect()
}

/// `buildBody(includeUsage, includeParallel, includeCacheKey)`：出站请求体。
///
/// 键序是契约：`extraBody` 最后展开，同名键**覆盖值但保留原位置**（JS 展开的语义），
/// 而 `cache_control` / `prompt_cache_key` 的位置直接决定缓存前缀。
pub fn build_body(
    provider: &Value,
    messages: &[Value],
    tools: &[Value],
    tool_choice: Option<&str>,
    include_usage: bool,
    include_parallel: bool,
    include_cache_key: bool,
) -> Value {
    let mut body = serde_json::Map::new();
    body.insert(
        "model".to_owned(),
        provider.get("model").cloned().unwrap_or(Value::Null),
    );
    body.insert(
        "messages".to_owned(),
        Value::Array(to_wire_messages(messages)),
    );
    body.insert("tools".to_owned(), Value::Array(tools.to_vec()));
    body.insert("stream".to_owned(), Value::Bool(true));
    if include_parallel {
        body.insert("parallel_tool_calls".to_owned(), Value::Bool(true));
    }
    if include_cache_key && supports_chat_prompt_cache_key(provider) {
        if let Some(key) = provider.get("promptCacheKey").and_then(Value::as_str) {
            body.insert("prompt_cache_key".to_owned(), Value::String(key.to_owned()));
        }
    }
    if include_usage {
        body.insert(
            "stream_options".to_owned(),
            serde_json::json!({ "include_usage": true }),
        );
    }
    if let Some(max_tokens) = provider.get("maxTokens").filter(|v| !v.is_null()) {
        body.insert("max_tokens".to_owned(), max_tokens.clone());
    }
    if let Some(effort) = provider.get("reasoningEffort").and_then(Value::as_str) {
        body.insert(
            "reasoning_effort".to_owned(),
            Value::String(effort.to_owned()),
        );
    }
    if tool_choice == Some("none") && !tools.is_empty() {
        body.insert("tool_choice".to_owned(), Value::String("none".to_owned()));
    }
    // 用户自定义字段最后展开：同名覆盖内置（用于网关特有的开关）
    if let Some(extra) = provider.get("extraBody").and_then(Value::as_object) {
        for (key, value) in extra {
            body.insert(key.clone(), value.clone());
        }
    }
    Value::Object(body)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunks_of(lines: &[&str]) -> Vec<Vec<u8>> {
        lines
            .iter()
            .map(|line| format!("{line}\n\n").into_bytes())
            .collect()
    }

    #[test]
    fn plain_text_stream_yields_the_concatenated_content() {
        let outcome = replay(&chunks_of(&[
            r#"data: {"choices":[{"delta":{"content":"你"}}]}"#,
            r#"data: {"choices":[{"delta":{"content":"好"}}]}"#,
            r#"data: {"choices":[{"delta":{},"finish_reason":"stop"}]}"#,
            "data: [DONE]",
        ]))
        .unwrap();
        assert_eq!(outcome.message.content.as_deref(), Some("你好"));
        assert_eq!(outcome.finish_reason.as_deref(), Some("stop"));
        assert!(outcome.message.tool_calls.is_none());
        assert!(outcome.usage.is_none());
    }

    #[test]
    fn a_stream_without_done_or_finish_reason_is_incomplete() {
        let error = replay(&chunks_of(&[
            r#"data: {"choices":[{"delta":{"content":"x"}}]}"#,
        ]));
        assert_eq!(error, Err(ReplayError::Incomplete));
    }

    #[test]
    fn an_error_frame_aborts_the_stream() {
        let error = replay(&chunks_of(&[r#"data: {"error":{"message":"boom"}}"#]));
        assert_eq!(error, Err(ReplayError::Provider("boom".to_owned())));
    }

    #[test]
    fn malformed_frames_and_non_data_lines_are_skipped() {
        let outcome = replay(&chunks_of(&[
            ": keepalive",
            "data: not json",
            r#"data: {"choices":[{"delta":{"content":"ok"}}]}"#,
            "data: [DONE]",
        ]))
        .unwrap();
        assert_eq!(outcome.message.content.as_deref(), Some("ok"));
    }

    #[test]
    fn done_stops_processing_later_frames() {
        let outcome = replay(&chunks_of(&[
            r#"data: {"choices":[{"delta":{"content":"a"}}]}"#,
            "data: [DONE]",
            r#"data: {"choices":[{"delta":{"content":"b"}}]}"#,
        ]))
        .unwrap();
        assert_eq!(outcome.message.content.as_deref(), Some("a"));
    }

    #[test]
    fn tool_calls_accumulate_by_index_and_sort_ascending() {
        let outcome = replay(&chunks_of(&[
            r#"data: {"choices":[{"delta":{"tool_calls":[{"index":1,"id":"b","function":{"name":"second","arguments":"{\"x\":"}}]}}]}"#,
            r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"a","function":{"name":"first","arguments":"{"}}]}}]}"#,
            r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"}"}}]}}]}"#,
            r#"data: {"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#,
            "data: [DONE]",
        ]))
        .unwrap();
        let calls = outcome.message.tool_calls.unwrap();
        assert_eq!(calls.len(), 2);
        // 按 index 升序，不是到达顺序
        assert_eq!(calls[0].id, "a");
        assert_eq!(calls[0].function.name, "first");
        assert_eq!(calls[0].function.arguments, "{}");
        assert_eq!(calls[1].id, "b");
        assert_eq!(calls[1].function.arguments, "{\"x\":");
        // 有工具调用时 content 是 null（没有文本）
        assert_eq!(outcome.message.content, None);
        assert_eq!(outcome.finish_reason.as_deref(), Some("tool_calls"));
    }

    #[test]
    fn reasoning_comes_from_reasoning_content_or_reasoning() {
        let outcome = replay(&chunks_of(&[
            r#"data: {"choices":[{"delta":{"reasoning_content":"想"}}]}"#,
            r#"data: {"choices":[{"delta":{"reasoning":"法"}}]}"#,
            r#"data: {"choices":[{"delta":{"content":"答"}}]}"#,
            "data: [DONE]",
        ]))
        .unwrap();
        assert_eq!(outcome.message.reasoning.as_deref(), Some("想法"));
        assert_eq!(outcome.message.content.as_deref(), Some("答"));
    }

    #[test]
    fn usage_uses_nested_cached_tokens_and_clamps_to_prompt() {
        let raw: Value = serde_json::json!({
            "prompt_tokens": 100,
            "completion_tokens": 20,
            "prompt_tokens_details": { "cached_tokens": 150 }
        });
        let usage = derive_usage(&raw);
        // 聚合代理会报出 cached > prompt：夹到 prompt_tokens，否则命中率 >100%
        assert_eq!(usage.cache_read_tokens, Some(100));
        assert_eq!(usage.input_tokens, Some(100));
        assert_eq!(usage.uncached_input_tokens, Some(0));
        assert_eq!(usage.output_tokens, Some(20));
        assert_eq!(usage.cache_write_tokens, None);
    }

    #[test]
    fn exclusive_prompt_adds_direct_cache_fields_on_top_of_prompt() {
        let raw: Value = serde_json::json!({
            "prompt_tokens": 10,
            "completion_tokens": 5,
            "cache_read_input_tokens": 90,
            "cache_creation_input_tokens": 7,
            "total_tokens": 112
        });
        let usage = derive_usage(&raw);
        // total = prompt + completion + read + write → 独占口径
        assert_eq!(usage.input_tokens, Some(107));
        assert_eq!(usage.uncached_input_tokens, Some(10));
        // 独占口径不夹取
        assert_eq!(usage.cache_read_tokens, Some(90));
        assert_eq!(usage.cache_write_tokens, Some(7));
    }

    #[test]
    fn deepseek_hit_tokens_take_precedence_over_the_miss_derivation() {
        let raw: Value = serde_json::json!({
            "prompt_tokens": 100,
            "prompt_cache_hit_tokens": 40,
            "prompt_cache_miss_tokens": 60
        });
        let usage = derive_usage(&raw);
        assert_eq!(usage.cache_read_tokens, Some(40));
        assert_eq!(usage.uncached_input_tokens, Some(60));
    }

    #[test]
    fn missing_prompt_tokens_omits_the_derived_fields() {
        let usage = derive_usage(&serde_json::json!({ "completion_tokens": 3 }));
        assert_eq!(usage.input_tokens, None);
        assert_eq!(usage.uncached_input_tokens, None);
        assert_eq!(usage.output_tokens, Some(3));
    }

    #[test]
    fn chunk_boundaries_do_not_change_the_result() {
        let whole = r#"data: {"choices":[{"delta":{"content":"你好世界"}}]}"#.to_owned()
            + "\n\ndata: [DONE]\n\n";
        let bytes = whole.into_bytes();
        // 把「好」的字节能从中间切开
        let cut = bytes.iter().position(|&b| b == 0xE5).unwrap() + 1;
        let split = vec![bytes[..cut].to_vec(), bytes[cut..].to_vec()];
        let outcome = replay(&split).unwrap();
        assert_eq!(outcome.message.content.as_deref(), Some("你好世界"));
    }
}
