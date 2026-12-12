//! Anthropic Messages 的入站解析：SSE 分块 → 结果。
//!
//! 与 `src/agent/anthropic.ts` 的 `streamAnthropicMessages` 逐条对齐（不含回调副作用）。
//!
//! 与 chat-completions 的三处不同：
//! - 思考块按 content block index 累积，**只有文本与签名都完整的块**才能回灌；
//! - `finishReason` 由 `message_delta.delta.stop_reason` 映射（`max_tokens`→`length`、
//!   `tool_use`→`tool_calls`、其余→`stop`）；
//! - `usage` **总是**存在：没有输入/缓存字段时是 `{ outputTokens }`（可能是 `{}`）。

use std::collections::BTreeMap;

use meow_protocol::{
    AnthropicThinkingBlock, AssistantMessage, StreamOutcome, TokenUsage, ToolCall, ToolCallFunction,
};
use serde_json::Value;

use crate::{Frame, ReplayError, frames, number, truthy_str};

/// 累积中的思考块：`thinking` 按 index 攒文本与签名，`redacted_thinking` 只有 data。
enum ThinkingBlock {
    Thinking {
        text: Vec<String>,
        signature: String,
    },
    Redacted {
        data: String,
    },
}

pub fn replay(chunks: &[Vec<u8>]) -> Result<StreamOutcome, ReplayError> {
    let mut content: Vec<String> = Vec::new();
    let mut reasoning: Vec<String> = Vec::new();
    let mut tool_calls: BTreeMap<i64, ToolCall> = BTreeMap::new();
    let mut thinking_blocks: BTreeMap<i64, ThinkingBlock> = BTreeMap::new();
    let mut input_tokens: Option<f64> = None;
    let mut output_tokens: Option<f64> = None;
    let mut cached_input_tokens: Option<f64> = None;
    let mut cache_creation_tokens: Option<f64> = None;
    let mut finish_reason: Option<String> = None;
    let mut saw_terminal = false;

    // 输入与缓存用 max 合并（避免后来的 0 覆盖真实值），输出取最后一次
    let mut apply_usage = |usage: Option<&Value>| {
        let Some(usage) = usage else { return };
        if let Some(value) = number(usage.get("input_tokens")) {
            input_tokens = Some(input_tokens.unwrap_or(0.0).max(value));
        }
        if let Some(value) = number(usage.get("output_tokens")) {
            output_tokens = Some(value);
        }
        if let Some(value) = number(usage.get("cache_read_input_tokens")) {
            cached_input_tokens = Some(cached_input_tokens.unwrap_or(0.0).max(value));
        }
        if let Some(value) = number(usage.get("cache_creation_input_tokens")) {
            cache_creation_tokens = Some(cache_creation_tokens.unwrap_or(0.0).max(value));
        }
    };

    for frame in frames(chunks) {
        let chunk = match frame {
            Frame::Done => {
                saw_terminal = true;
                break;
            }
            Frame::Json(chunk) => chunk,
        };
        if let Some(message) = truthy_str(chunk.get("error").and_then(|e| e.get("message"))) {
            return Err(ReplayError::Provider(message.to_owned()));
        }
        let kind = chunk
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if kind == "message_stop" {
            saw_terminal = true;
        }

        // message_start / message_delta 都可能带用量，两个位置都要看
        apply_usage(chunk.get("message").and_then(|m| m.get("usage")));
        apply_usage(chunk.get("usage"));

        if kind == "message_delta" {
            if let Some(stop) = truthy_str(chunk.get("delta").and_then(|d| d.get("stop_reason"))) {
                finish_reason = Some(
                    match stop {
                        "max_tokens" => "length",
                        "tool_use" => "tool_calls",
                        _ => "stop",
                    }
                    .to_owned(),
                );
            }
        }

        if kind == "content_block_start" {
            let index = number(chunk.get("index")).unwrap_or(0.0) as i64;
            let block = chunk.get("content_block");
            let block_type = block.and_then(|b| b.get("type")).and_then(Value::as_str);
            match block_type {
                Some("thinking") => {
                    thinking_blocks.insert(
                        index,
                        ThinkingBlock::Thinking {
                            text: vec![
                                block
                                    .and_then(|b| b.get("thinking"))
                                    .and_then(Value::as_str)
                                    .unwrap_or_default()
                                    .to_owned(),
                            ],
                            signature: String::new(),
                        },
                    );
                }
                Some("redacted_thinking") => {
                    thinking_blocks.insert(
                        index,
                        ThinkingBlock::Redacted {
                            data: block
                                .and_then(|b| b.get("data"))
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_owned(),
                        },
                    );
                }
                Some("tool_use") => {
                    // 有的网关把完整参数直接放在 content_block.input（不再发
                    // input_json_delta）；`{}` 是流式开头的占位，留给增量拼。
                    let initial = block.and_then(|b| b.get("input")).filter(|input| {
                        input.as_object().is_some_and(|map| !map.is_empty())
                            || input.as_array().is_some_and(|list| !list.is_empty())
                    });
                    tool_calls.insert(
                        index,
                        ToolCall {
                            id: block
                                .and_then(|b| b.get("id"))
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_owned(),
                            kind: "function".to_owned(),
                            function: ToolCallFunction {
                                name: block
                                    .and_then(|b| b.get("name"))
                                    .and_then(Value::as_str)
                                    .unwrap_or_default()
                                    .to_owned(),
                                arguments: initial
                                    .map(|input| input.to_string())
                                    .unwrap_or_default(),
                            },
                        },
                    );
                }
                _ => {}
            }
            continue;
        }

        if kind == "content_block_delta" {
            let index = number(chunk.get("index")).unwrap_or(0.0) as i64;
            let delta = chunk.get("delta");
            let delta_type = delta.and_then(|d| d.get("type")).and_then(Value::as_str);
            match delta_type {
                // 签名增量：与 thinking 文本一起构成可回灌的完整块
                Some("signature_delta") => {
                    if let Some(signature) = truthy_str(delta.and_then(|d| d.get("signature"))) {
                        if let Some(ThinkingBlock::Thinking { signature: acc, .. }) =
                            thinking_blocks.get_mut(&index)
                        {
                            acc.push_str(signature);
                        }
                    }
                }
                Some("thinking_delta") => {
                    if let Some(thinking) = truthy_str(delta.and_then(|d| d.get("thinking"))) {
                        reasoning.push(thinking.to_owned());
                        if let Some(ThinkingBlock::Thinking { text, .. }) =
                            thinking_blocks.get_mut(&index)
                        {
                            text.push(thinking.to_owned());
                        }
                    }
                }
                Some("text_delta") => {
                    if let Some(text) = truthy_str(delta.and_then(|d| d.get("text"))) {
                        content.push(text.to_owned());
                    }
                }
                // 工具参数按增量累加
                Some("input_json_delta") => {
                    if let Some(partial) = truthy_str(delta.and_then(|d| d.get("partial_json"))) {
                        if let Some(call) = tool_calls.get_mut(&index) {
                            call.function.arguments.push_str(partial);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    if !saw_terminal && finish_reason.is_none() {
        return Err(ReplayError::Incomplete);
    }

    let text = content.concat();
    let reasoning_text = reasoning.concat();
    let calls: Vec<ToolCall> = tool_calls.into_values().collect();
    // 只有文本与签名都完整的块才能回灌；缺签名的思考块宁可丢弃
    let thinking: Vec<AnthropicThinkingBlock> = thinking_blocks
        .into_values()
        .filter_map(|block| match block {
            ThinkingBlock::Redacted { data } => {
                (!data.is_empty()).then(|| AnthropicThinkingBlock {
                    kind: "redacted_thinking".to_owned(),
                    thinking: None,
                    signature: None,
                    data: Some(data),
                })
            }
            ThinkingBlock::Thinking { text, signature } => {
                let joined = text.concat();
                (!joined.is_empty() && !signature.is_empty()).then(|| AnthropicThinkingBlock {
                    kind: "thinking".to_owned(),
                    thinking: Some(joined),
                    signature: Some(signature),
                    data: None,
                })
            }
        })
        .collect();

    let message = AssistantMessage {
        role: "assistant".to_owned(),
        content: if calls.is_empty() {
            Some(text)
        } else {
            (!text.is_empty()).then_some(text)
        },
        reasoning: (!reasoning_text.is_empty()).then_some(reasoning_text),
        anthropic_thinking: (!thinking.is_empty()).then_some(thinking),
        tool_calls: (!calls.is_empty()).then_some(calls),
    };

    // `usage: usageSample ?? { outputTokens }`：usage 总是存在，没有输入/缓存字段时只剩输出
    let has_usage =
        input_tokens.is_some() || cached_input_tokens.is_some() || cache_creation_tokens.is_some();
    let usage = if has_usage {
        TokenUsage {
            // Anthropic 的 input_tokens 不含缓存部分：总输入 = 普通输入 + 缓存读 + 缓存写
            input_tokens: to_count(Some(
                input_tokens.unwrap_or(0.0)
                    + cached_input_tokens.unwrap_or(0.0)
                    + cache_creation_tokens.unwrap_or(0.0),
            )),
            // input_tokens 本身就是「没命中也没写入」的那部分
            uncached_input_tokens: to_count(input_tokens),
            output_tokens: to_count(output_tokens),
            cache_read_tokens: to_count(cached_input_tokens),
            cache_write_tokens: to_count(cache_creation_tokens),
        }
    } else {
        TokenUsage {
            input_tokens: None,
            uncached_input_tokens: None,
            output_tokens: to_count(output_tokens),
            cache_read_tokens: None,
            cache_write_tokens: None,
        }
    };

    Ok(StreamOutcome {
        message,
        usage: Some(usage),
        finish_reason,
        response_id: None,
    })
}

fn to_count(value: Option<f64>) -> Option<u32> {
    value.map(|number| number.max(0.0) as u32)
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
    fn text_stream_with_message_stop() {
        let outcome = replay(&chunks_of(&[
            r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"你"}}"#,
            r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"好"}}"#,
            r#"data: {"type":"message_delta","delta":{"stop_reason":"end_turn"}}"#,
            r#"data: {"type":"message_stop"}"#,
        ]))
        .unwrap();
        assert_eq!(outcome.message.content.as_deref(), Some("你好"));
        assert_eq!(outcome.finish_reason.as_deref(), Some("stop"));
        // usage 总是存在：没有输入/缓存字段时只剩输出（这里是 undefined → `{}`）
        assert_eq!(
            outcome.usage,
            Some(TokenUsage {
                input_tokens: None,
                uncached_input_tokens: None,
                output_tokens: None,
                cache_read_tokens: None,
                cache_write_tokens: None,
            })
        );
    }

    #[test]
    fn stop_reason_maps_to_the_openai_vocabulary() {
        for (stop, expected) in [
            ("max_tokens", "length"),
            ("tool_use", "tool_calls"),
            ("end_turn", "stop"),
            ("stop_sequence", "stop"),
        ] {
            let outcome = replay(&chunks_of(&[&format!(
                r#"data: {{"type":"message_delta","delta":{{"stop_reason":"{stop}"}}}}"#
            )]))
            .unwrap();
            assert_eq!(outcome.finish_reason.as_deref(), Some(expected), "{stop}");
        }
    }

    #[test]
    fn usage_merges_by_max_for_input_and_cache_but_takes_the_last_output() {
        let outcome = replay(&chunks_of(&[
            r#"data: {"type":"message_start","message":{"usage":{"input_tokens":100,"output_tokens":1,"cache_read_input_tokens":50,"cache_creation_input_tokens":10}}}"#,
            // 后来的 0 不能覆盖真实值
            r#"data: {"type":"message_delta","usage":{"input_tokens":0,"output_tokens":7,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}}"#,
            r#"data: {"type":"message_stop"}"#,
        ]))
        .unwrap();
        let usage = outcome.usage.unwrap();
        // 总输入 = 普通输入 + 缓存读 + 缓存写
        assert_eq!(usage.input_tokens, Some(160));
        assert_eq!(usage.uncached_input_tokens, Some(100));
        assert_eq!(usage.cache_read_tokens, Some(50));
        assert_eq!(usage.cache_write_tokens, Some(10));
        // 输出取最后一次
        assert_eq!(usage.output_tokens, Some(7));
    }

    #[test]
    fn thinking_blocks_need_both_text_and_signature_to_be_kept() {
        let outcome = replay(&chunks_of(&[
            r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}"#,
            r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"想"}}"#,
            r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig"}}"#,
            // 第二个块只有文本、没有签名：必须丢弃
            r#"data: {"type":"content_block_start","index":1,"content_block":{"type":"thinking","thinking":""}}"#,
            r#"data: {"type":"content_block_delta","index":1,"delta":{"type":"thinking_delta","thinking":"半截"}}"#,
            r#"data: {"type":"message_stop"}"#,
        ]))
        .unwrap();
        let thinking = outcome.message.anthropic_thinking.unwrap();
        assert_eq!(thinking.len(), 1);
        assert_eq!(thinking[0].kind, "thinking");
        assert_eq!(thinking[0].thinking.as_deref(), Some("想"));
        assert_eq!(thinking[0].signature.as_deref(), Some("sig"));
        // reasoning 是所有 thinking_delta 的拼接，与能否回灌无关
        assert_eq!(outcome.message.reasoning.as_deref(), Some("想半截"));
    }

    #[test]
    fn redacted_thinking_is_kept_with_its_data() {
        let outcome = replay(&chunks_of(&[
            r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"redacted_thinking","data":"enc"}}"#,
            r#"data: {"type":"message_stop"}"#,
        ]))
        .unwrap();
        let thinking = outcome.message.anthropic_thinking.unwrap();
        assert_eq!(thinking.len(), 1);
        assert_eq!(thinking[0].kind, "redacted_thinking");
        assert_eq!(thinking[0].data.as_deref(), Some("enc"));
        assert_eq!(thinking[0].thinking, None);
    }

    #[test]
    fn tool_use_blocks_accumulate_arguments_by_index() {
        let outcome = replay(&chunks_of(&[
            r#"data: {"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"b","name":"second"}}"#,
            r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"a","name":"first"}}"#,
            r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"k\":"}}"#,
            r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"1}"}}"#,
            r#"data: {"type":"message_stop"}"#,
        ]))
        .unwrap();
        let calls = outcome.message.tool_calls.unwrap();
        // 按 index 升序，不是到达顺序
        assert_eq!(calls[0].id, "a");
        assert_eq!(calls[0].function.name, "first");
        assert_eq!(calls[0].function.arguments, "{\"k\":1}");
        assert_eq!(calls[1].id, "b");
        assert_eq!(calls[1].function.arguments, "");
        // 有工具调用时 content 是 null
        assert_eq!(outcome.message.content, None);
    }

    #[test]
    fn tool_use_input_without_deltas_is_kept() {
        // 有的网关不发 input_json_delta，直接把完整 input 放在 content_block_start
        let outcome = replay(&chunks_of(&[
            r#"data: {"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"a","name":"ask_user","input":{"questions":[{"question":"q","options":["A","B"]}]}}}"#,
            r#"data: {"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":2}}"#,
            r#"data: {"type":"message_stop"}"#,
        ]))
        .unwrap();
        let calls = outcome.message.tool_calls.unwrap();
        assert_eq!(
            calls[0].function.arguments,
            r#"{"questions":[{"question":"q","options":["A","B"]}]}"#
        );
    }

    #[test]
    fn an_error_frame_aborts_the_stream() {
        let error = replay(&chunks_of(&[r#"data: {"error":{"message":"boom"}}"#]));
        assert_eq!(error, Err(ReplayError::Provider("boom".to_owned())));
    }

    #[test]
    fn a_stream_without_a_terminal_frame_is_incomplete() {
        let error = replay(&chunks_of(&[
            r#"data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"x"}}"#,
        ]));
        assert_eq!(error, Err(ReplayError::Incomplete));
    }
}
