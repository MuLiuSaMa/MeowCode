//! OpenAI Responses 的入站解析：SSE 分块 → 结果。
//!
//! 与 `src/agent/responses.ts` 的 `streamResponses` 逐条对齐（不含回调副作用）。
//!
//! 三处最容易错的地方：
//! - 工具调用按 `call_id` / `id` 合并，且 **Map 保留插入顺序**——`function_call_arguments.delta`
//!   取的是「最后一个插入的」调用，不是 key 最大的那个；
//! - 合并时 JS 的对象别名语义：两个 key 可能指向同一个对象，`values()` 会把它产出两次，
//!   所以这里用 `Rc<RefCell<ToolCall>>` 而不是克隆；
//! - 终态只认 `sawTerminal`（`[DONE]` / `response.completed` / `response.incomplete`），
//!   没有 `finishReason` 兜底——与另外两个协议不同。

use std::cell::RefCell;
use std::rc::Rc;

use meow_protocol::{AssistantMessage, StreamOutcome, TokenUsage, ToolCall, ToolCallFunction};
use serde_json::Value;

use crate::{Frame, ReplayError, frames, number, truthy, truthy_str};

/// 插入顺序的字符串键映射，值共享可变借用（对齐 JS 的对象别名）。
type CallMap = Vec<(String, Rc<RefCell<ToolCall>>)>;

/// `Map.set`：键已存在则原位替换（位置不变），否则追加到末尾。
fn map_set(map: &mut CallMap, key: &str, value: Rc<RefCell<ToolCall>>) {
    match map.iter().position(|(existing, _)| existing == key) {
        Some(index) => map[index].1 = value,
        None => map.push((key.to_owned(), value)),
    }
}

/// `registerToolCall`：按 `call_id` / `id` 合并，避免同一次调用被执行两遍。
fn register_tool_call(map: &mut CallMap, item: &Value, complete: bool) {
    let call_id = truthy_str(item.get("call_id"));
    let id = truthy_str(item.get("id"));
    let Some(primary) = call_id.or(id) else {
        return;
    };

    // 先按 primaryId 找；找不到再按 [call_id, id] 依次找
    let mut found: Option<(usize, String)> = map
        .iter()
        .position(|(key, _)| key == primary)
        .map(|index| (index, primary.to_owned()));
    if found.is_none() {
        for key in [call_id, id].into_iter().flatten() {
            if let Some(index) = map.iter().position(|(existing, _)| existing == key) {
                found = Some((index, key.to_owned()));
                break;
            }
        }
    }

    match found {
        Some((index, existing_key)) => {
            let existing = if existing_key != primary {
                map.remove(index).1
            } else {
                Rc::clone(&map[index].1)
            };
            {
                let mut call = existing.borrow_mut();
                if let Some(cid) = call_id {
                    call.id = cid.to_owned();
                }
                if let Some(name) = truthy_str(item.get("name")) {
                    call.function.name = name.to_owned();
                }
                // 只有 complete 才整体覆盖参数；增量阶段保留累加结果
                if complete {
                    if let Some(arguments) = item.get("arguments").filter(|v| !v.is_null()) {
                        call.function.arguments = arguments.as_str().unwrap_or_default().to_owned();
                    }
                }
            }
            let key = existing.borrow().id.clone();
            map_set(map, &key, existing);
        }
        None => {
            map_set(
                map,
                primary,
                Rc::new(RefCell::new(ToolCall {
                    id: call_id.unwrap_or(primary).to_owned(),
                    kind: "function".to_owned(),
                    function: ToolCallFunction {
                        name: truthy_str(item.get("name")).unwrap_or_default().to_owned(),
                        arguments: if complete {
                            item.get("arguments")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_owned()
                        } else {
                            String::new()
                        },
                    },
                })),
            );
        }
    }
}

/// `incremental_active` 决定是否回传 `responseId`（调用方据此续接增量链）。
pub fn replay(chunks: &[Vec<u8>], incremental_active: bool) -> Result<StreamOutcome, ReplayError> {
    let mut content: Vec<String> = Vec::new();
    let mut reasoning: Vec<String> = Vec::new();
    let mut tool_calls: CallMap = Vec::new();
    let mut usage: Option<TokenUsage> = None;
    let mut finish_reason: Option<String> = None;
    let mut saw_terminal = false;
    let mut stored_response_id: Option<String> = None;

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
        if kind == "response.failed" {
            let message = truthy_str(
                chunk
                    .get("response")
                    .and_then(|r| r.get("error"))
                    .and_then(|e| e.get("message")),
            )
            .unwrap_or("Model response failed.");
            return Err(ReplayError::Provider(message.to_owned()));
        }
        let terminal = kind == "response.completed" || kind == "response.incomplete";
        if terminal {
            saw_terminal = true;
        }

        // 思考摘要增量
        if kind == "response.reasoning_summary_text.delta" {
            if let Some(delta) = truthy_str(chunk.get("delta")) {
                reasoning.push(delta.to_owned());
            }
            continue;
        }
        // 原始 reasoning 增量 / reasoning output item：只算「有进展」，不进结果
        if kind == "response.reasoning_text.delta" {
            continue;
        }
        if (kind == "response.output_item.added" || kind == "response.output_item.done")
            && chunk
                .get("item")
                .and_then(|i| i.get("type"))
                .and_then(Value::as_str)
                == Some("reasoning")
        {
            continue;
        }
        if kind == "response.output_text.delta" {
            if let Some(delta) = truthy_str(chunk.get("delta")) {
                content.push(delta.to_owned());
            }
            continue;
        }
        let item_is_function_call = chunk
            .get("item")
            .and_then(|i| i.get("type"))
            .and_then(Value::as_str)
            == Some("function_call");
        if kind == "response.output_item.added" && item_is_function_call {
            if let Some(item) = chunk.get("item") {
                register_tool_call(&mut tool_calls, item, false);
            }
            continue;
        }
        if kind == "response.output_item.done" && item_is_function_call {
            if let Some(item) = chunk.get("item") {
                register_tool_call(&mut tool_calls, item, true);
            }
            continue;
        }
        if terminal {
            // 终态 output 兜底：部分网关不流 added/delta，只在 completed 里给完整调用
            for item in chunk
                .get("response")
                .and_then(|r| r.get("output"))
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or_default()
            {
                if item.get("type").and_then(Value::as_str) == Some("function_call") {
                    register_tool_call(&mut tool_calls, item, true);
                }
            }
        }
        if kind == "response.function_call_arguments.delta" {
            if let Some(delta) = truthy_str(chunk.get("delta")) {
                // `[...toolCalls.values()].at(-1)`：最后一个插入的，不是 key 最大的
                if let Some((_, current)) = tool_calls.last() {
                    current.borrow_mut().function.arguments.push_str(delta);
                }
            }
            continue;
        }

        if terminal {
            if let Some(reported) = chunk.get("response").and_then(|r| r.get("usage")) {
                let details = reported.get("input_tokens_details");
                let cached = number(details.and_then(|d| d.get("cached_tokens")));
                let cache_write = number(details.and_then(|d| d.get("cache_write_tokens")));
                let input = number(reported.get("input_tokens"));
                usage = Some(TokenUsage {
                    // input_tokens 已包含缓存命中部分，原样作为总输入
                    input_tokens: to_count(input),
                    // 扣掉 cached 与 write 才是真正没走缓存的输入
                    uncached_input_tokens: to_count(input.map(|value| {
                        (value - cached.unwrap_or(0.0) - cache_write.unwrap_or(0.0)).max(0.0)
                    })),
                    output_tokens: to_count(number(reported.get("output_tokens"))),
                    cache_read_tokens: to_count(cached),
                    cache_write_tokens: to_count(cache_write),
                });
            }
        }

        if incremental_active {
            if let Some(id) = truthy_str(chunk.get("response").and_then(|r| r.get("id"))) {
                stored_response_id = Some(id.to_owned());
            }
        }

        let status_incomplete = chunk
            .get("response")
            .and_then(|r| r.get("status"))
            .and_then(Value::as_str)
            == Some("incomplete");
        if kind == "response.incomplete" || (status_incomplete && kind != "response.completed") {
            let reason = chunk
                .get("response")
                .and_then(|r| r.get("incomplete_details"))
                .and_then(|d| d.get("reason"))
                .and_then(Value::as_str);
            finish_reason = Some(
                if reason == Some("max_output_tokens") {
                    "length"
                } else {
                    "stop"
                }
                .to_owned(),
            );
        }
    }

    // 与另外两个协议不同：这里没有 finishReason 兜底
    if !saw_terminal {
        return Err(ReplayError::Incomplete);
    }

    let text = content.concat();
    let reasoning_text = reasoning.concat();
    let calls: Vec<ToolCall> = tool_calls
        .into_iter()
        .map(|(_, call)| call.borrow().clone())
        .collect();
    let message = AssistantMessage {
        role: "assistant".to_owned(),
        content: if calls.is_empty() {
            Some(text)
        } else {
            (!text.is_empty()).then_some(text)
        },
        reasoning: (!reasoning_text.is_empty()).then_some(reasoning_text),
        anthropic_thinking: None,
        tool_calls: (!calls.is_empty()).then_some(calls),
    };

    Ok(StreamOutcome {
        message,
        usage,
        finish_reason,
        response_id: (incremental_active && stored_response_id.is_some())
            .then_some(stored_response_id)
            .flatten(),
    })
}

fn to_count(value: Option<f64>) -> Option<u32> {
    value.map(|number| number.max(0.0) as u32)
}

// ------------------------------------------------------------------ 出站请求体
//
// 与 `src/agent/responses.ts` 的 `toResponsesInput` / `responsesTools` / `buildBody` 以及
// `provider.ts` 的 responses 分支逐条对齐。键序是契约：`instructions` / `input` / `tools`
// 的位置决定缓存前缀，`extraBody` 最后展开（同名覆盖但保留原位置）。

/// `JSON.stringify` 会丢掉 `undefined`：缺省的键**不插**，显式 `null` 原样保留。
fn insert_if_present(out: &mut serde_json::Map<String, Value>, key: &str, value: Option<&Value>) {
    if let Some(value) = value {
        out.insert(key.to_owned(), value.clone());
    }
}

fn non_empty_array<'a>(message: &'a Value, key: &str) -> &'a [Value] {
    message
        .get(key)
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
}

fn input_image(image: &Value) -> Value {
    let mime = image
        .get("mimeType")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let data = image
        .get("data")
        .and_then(Value::as_str)
        .unwrap_or_default();
    serde_json::json!({
        "type": "input_image",
        "image_url": format!("data:{mime};base64,{data}"),
    })
}

fn input_file(document: &Value) -> Value {
    // `document.name || "document.pdf"`：空串也回落到默认名
    let name = truthy_str(document.get("name")).unwrap_or("document.pdf");
    let mime = document
        .get("mimeType")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let data = document
        .get("data")
        .and_then(Value::as_str)
        .unwrap_or_default();
    serde_json::json!({
        "type": "input_file",
        "filename": name,
        "file_data": format!("data:{mime};base64,{data}"),
    })
}

fn attachment_blocks(message: &Value, lead: Option<Value>) -> Vec<Value> {
    let mut blocks = lead.into_iter().collect::<Vec<_>>();
    blocks.extend(non_empty_array(message, "images").iter().map(input_image));
    blocks.extend(non_empty_array(message, "documents").iter().map(input_file));
    blocks
}

/// `provider.ts` 的 responses 分支：把 system 消息按顺序用 `\n\n` 拼成 `instructions`。
///
/// 只有 `content` 为真值的 system 消息参与（空串跳过）。
pub fn responses_instructions(messages: &[Value]) -> String {
    messages
        .iter()
        .filter(|message| message.get("role").and_then(Value::as_str) == Some("system"))
        .filter_map(|message| truthy_str(message.get("content")))
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// `responsesTools`：内部 `ToolDefinition[]` → Responses 线上形状。
pub fn responses_tools(tools: &[Value]) -> Vec<Value> {
    tools
        .iter()
        .map(|tool| {
            let function = tool.get("function");
            let mut out = serde_json::Map::new();
            out.insert("type".to_owned(), Value::String("function".to_owned()));
            insert_if_present(&mut out, "name", function.and_then(|f| f.get("name")));
            insert_if_present(
                &mut out,
                "description",
                function.and_then(|f| f.get("description")),
            );
            insert_if_present(
                &mut out,
                "parameters",
                function.and_then(|f| f.get("parameters")),
            );
            Value::Object(out)
        })
        .collect()
}

/// `toResponsesInput`：把内部消息列表摊平成 Responses 的 `input` 数组。
///
/// system 消息不进 `input`（走 `instructions`）；原生压缩的加密 item 逐字回放。
pub fn to_responses_input(messages: &[Value]) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    for message in messages {
        let role = message
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if role == "system" {
            continue;
        }
        if role == "native_compaction" {
            // 加密 item 必须逐字回放到生成它的端点，原样发出
            out.extend(
                message
                    .get("native")
                    .and_then(|native| native.get("items"))
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
                    .unwrap_or_default()
                    .iter()
                    .cloned(),
            );
            continue;
        }
        if role == "user" {
            let has_attachments = !non_empty_array(message, "images").is_empty()
                || !non_empty_array(message, "documents").is_empty();
            if has_attachments {
                // `message.content ? [input_text] : []`：空内容不发文本块
                let lead = truthy(message.get("content")).then(|| {
                    serde_json::json!({
                        "type": "input_text",
                        "text": message.get("content").cloned().unwrap_or(Value::Null),
                    })
                });
                out.push(serde_json::json!({
                    "role": "user",
                    "content": attachment_blocks(message, lead),
                }));
                continue;
            }
            // `message.content ?? ""`：null / 缺省都是空串，其余原样透传
            out.push(serde_json::json!({
                "role": "user",
                "content": message
                    .get("content")
                    .filter(|value| !value.is_null())
                    .cloned()
                    .unwrap_or_else(|| Value::String(String::new())),
            }));
            continue;
        }
        if role == "assistant" {
            if truthy(message.get("content")) {
                out.push(serde_json::json!({
                    "role": "assistant",
                    "content": message.get("content").cloned().unwrap_or(Value::Null),
                }));
            }
            for call in non_empty_array(message, "tool_calls") {
                let function = call.get("function");
                let mut item = serde_json::Map::new();
                item.insert("type".to_owned(), Value::String("function_call".to_owned()));
                insert_if_present(&mut item, "call_id", call.get("id"));
                insert_if_present(&mut item, "name", function.and_then(|f| f.get("name")));
                insert_if_present(
                    &mut item,
                    "arguments",
                    function.and_then(|f| f.get("arguments")),
                );
                out.push(Value::Object(item));
            }
            continue;
        }
        if role == "tool" {
            // function_call_output 只收字符串：附带的图片/文档必须拆成紧随的 user 消息，
            // 否则会被静默丢弃
            let mut item = serde_json::Map::new();
            item.insert(
                "type".to_owned(),
                Value::String("function_call_output".to_owned()),
            );
            insert_if_present(&mut item, "call_id", message.get("tool_call_id"));
            insert_if_present(&mut item, "output", message.get("content"));
            out.push(Value::Object(item));

            let has_attachments = !non_empty_array(message, "images").is_empty()
                || !non_empty_array(message, "documents").is_empty();
            if has_attachments {
                // `message.name ?? "tool"`：空串也保留（`??` 不是 `||`）
                let name = match message.get("name") {
                    Some(Value::String(name)) => name.clone(),
                    _ => "tool".to_owned(),
                };
                let lead = serde_json::json!({
                    "type": "input_text",
                    "text": format!("[Tool result attachments from {name}]"),
                });
                out.push(serde_json::json!({
                    "role": "user",
                    "content": attachment_blocks(message, Some(lead)),
                }));
            }
        }
    }
    out
}

/// `buildBody()`：Responses 的出站请求体。
///
/// `retention` 来自缓存计划（`prompt_cache_retention`，只在官方端点 + 白名单模型下发）。
/// 增量链：带 `responseId` 且 `fromIndex` 落在 `[0, input.length]` 内才只发新增项并携带
/// `previous_response_id`；否则全量。`store` 只跟「有没有给 incremental」走，与链是否可用无关。
pub fn build_body(
    provider: &Value,
    messages: &[Value],
    tools: &[Value],
    tool_choice: Option<&str>,
    retention: Option<&str>,
) -> Value {
    build_body_with(provider, messages, tools, tool_choice, retention, false)
}

/// `force_full` = Node 侧的 `sendIncremental = false`：链失效（response id 过期 / 网关不认
/// 增量字段）后的全量重发。`incrementalActive` 仍然为真，所以照样 `store:true` —— 重发的
/// 响应重新成为可续接的链首。
pub fn build_body_with(
    provider: &Value,
    messages: &[Value],
    tools: &[Value],
    tool_choice: Option<&str>,
    retention: Option<&str>,
    force_full: bool,
) -> Value {
    let instructions = responses_instructions(messages);
    let input = to_responses_input(messages);
    let wire_tools = responses_tools(tools);

    // `incrementalActive = Boolean(inc)`：给了对象就算开（链首请求也是 store:true）
    let incremental = provider
        .get("incremental")
        .filter(|value| value.is_object());
    let incremental_active = incremental.is_some();
    let response_id = incremental.and_then(|inc| truthy_str(inc.get("responseId")));
    let from_index = incremental
        .and_then(|inc| inc.get("fromIndex"))
        .and_then(Value::as_f64);
    // `typeof inc.fromIndex === "number" && fromIndex >= 0 && fromIndex <= input.length`
    let chain_usable = !force_full
        && response_id.is_some()
        && from_index.is_some_and(|from| from >= 0.0 && from <= input.len() as f64);

    let sent_input = if chain_usable {
        // `input.slice(fromIndex)`：`slice` 会对小数取整
        let from = (from_index.unwrap_or(0.0).floor().max(0.0) as usize).min(input.len());
        input[from..].to_vec()
    } else {
        input.clone()
    };

    let mut body = serde_json::Map::new();
    body.insert(
        "model".to_owned(),
        provider.get("model").cloned().unwrap_or(Value::Null),
    );
    // `instructions || undefined`：空串不发这个键
    if !instructions.is_empty() {
        body.insert("instructions".to_owned(), Value::String(instructions));
    }
    body.insert("input".to_owned(), Value::Array(sent_input));
    if !wire_tools.is_empty() {
        body.insert("tools".to_owned(), Value::Array(wire_tools));
    }
    if tool_choice == Some("none") && !tools.is_empty() {
        body.insert("tool_choice".to_owned(), Value::String("none".to_owned()));
    }
    body.insert("stream".to_owned(), Value::Bool(true));
    // 增量模式必须 store:true（previous_response_id 依赖服务端留存）；关闭时显式 false
    body.insert("store".to_owned(), Value::Bool(incremental_active));
    if chain_usable {
        if let Some(id) = response_id {
            body.insert(
                "previous_response_id".to_owned(),
                Value::String(id.to_owned()),
            );
        }
    }
    if let Some(key) = truthy_str(provider.get("promptCacheKey")) {
        body.insert("prompt_cache_key".to_owned(), Value::String(key.to_owned()));
    }
    if let Some(retention) = retention {
        body.insert(
            "prompt_cache_retention".to_owned(),
            Value::String(retention.to_owned()),
        );
    }
    // `options.maxTokens ? … : {}`：0 也不发
    if let Some(max_tokens) = provider
        .get("maxTokens")
        .filter(|value| truthy(Some(value)))
    {
        body.insert("max_output_tokens".to_owned(), max_tokens.clone());
    }
    if let Some(effort) = truthy_str(provider.get("reasoningEffort")) {
        let mut reasoning = serde_json::Map::new();
        reasoning.insert("effort".to_owned(), Value::String(effort.to_owned()));
        // 思考摘要默认不下发：summary 会额外产出 token
        if let Some(summary) =
            truthy_str(provider.get("reasoningSummary")).filter(|summary| *summary != "none")
        {
            reasoning.insert("summary".to_owned(), Value::String(summary.to_owned()));
        }
        body.insert("reasoning".to_owned(), Value::Object(reasoning));
    }
    // 用户自定义字段最后展开：同名覆盖内置（网关特有的开关）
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
    fn text_deltas_and_completed() {
        let outcome = replay(
            &chunks_of(&[
                r#"data: {"type":"response.output_text.delta","delta":"你"}"#,
                r#"data: {"type":"response.output_text.delta","delta":"好"}"#,
                r#"data: {"type":"response.completed","response":{"id":"resp_1"}}"#,
            ]),
            false,
        )
        .unwrap();
        assert_eq!(outcome.message.content.as_deref(), Some("你好"));
        assert_eq!(outcome.finish_reason, None);
        // 未开增量链：不回传 responseId
        assert_eq!(outcome.response_id, None);
    }

    #[test]
    fn response_id_only_comes_back_on_an_incremental_chain() {
        let chunks =
            chunks_of(&[r#"data: {"type":"response.completed","response":{"id":"resp_1"}}"#]);
        assert_eq!(
            replay(&chunks, true).unwrap().response_id.as_deref(),
            Some("resp_1")
        );
        assert_eq!(replay(&chunks, false).unwrap().response_id, None);
    }

    #[test]
    fn reasoning_summary_feeds_reasoning() {
        let outcome = replay(
            &chunks_of(&[
                r#"data: {"type":"response.reasoning_summary_text.delta","delta":"想"}"#,
                // 原始 reasoning 增量只算「有进展」，不进结果
                r#"data: {"type":"response.reasoning_text.delta","delta":"不该出现"}"#,
                r#"data: {"type":"response.output_text.delta","delta":"答"}"#,
                r#"data: {"type":"response.completed"}"#,
            ]),
            false,
        )
        .unwrap();
        assert_eq!(outcome.message.reasoning.as_deref(), Some("想"));
        assert_eq!(outcome.message.content.as_deref(), Some("答"));
    }

    #[test]
    fn usage_subtracts_cached_and_write_from_input() {
        let outcome = replay(
            &chunks_of(&[
                r#"data: {"type":"response.completed","response":{"usage":{"input_tokens":100,"output_tokens":5,"input_tokens_details":{"cached_tokens":30,"cache_write_tokens":10}}}}"#,
            ]),
            false,
        )
        .unwrap();
        let usage = outcome.usage.unwrap();
        assert_eq!(usage.input_tokens, Some(100));
        assert_eq!(usage.uncached_input_tokens, Some(60));
        assert_eq!(usage.cache_read_tokens, Some(30));
        assert_eq!(usage.cache_write_tokens, Some(10));
        assert_eq!(usage.output_tokens, Some(5));
    }

    #[test]
    fn function_calls_merge_across_added_delta_and_done() {
        let outcome = replay(
            &chunks_of(&[
                r#"data: {"type":"response.output_item.added","item":{"type":"function_call","call_id":"c1","name":"f"}}"#,
                r#"data: {"type":"response.function_call_arguments.delta","delta":"{\"k\":"}"#,
                r#"data: {"type":"response.function_call_arguments.delta","delta":"1}"}"#,
                r#"data: {"type":"response.output_item.done","item":{"type":"function_call","call_id":"c1","name":"f","arguments":"{\"k\":1}"}}"#,
                r#"data: {"type":"response.completed"}"#,
            ]),
            false,
        )
        .unwrap();
        let calls = outcome.message.tool_calls.unwrap();
        // 合并成一条，不是两条
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].id, "c1");
        assert_eq!(calls[0].function.arguments, "{\"k\":1}");
    }

    #[test]
    fn completed_output_is_a_fallback_for_gateways_that_do_not_stream() {
        let outcome = replay(
            &chunks_of(&[
                r#"data: {"type":"response.completed","response":{"output":[{"type":"function_call","call_id":"c1","name":"f","arguments":"{}"}]}}"#,
            ]),
            false,
        )
        .unwrap();
        let calls = outcome.message.tool_calls.unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].function.arguments, "{}");
    }

    #[test]
    fn incomplete_maps_max_output_tokens_to_length() {
        let outcome = replay(
            &chunks_of(&[
                r#"data: {"type":"response.incomplete","response":{"incomplete_details":{"reason":"max_output_tokens"}}}"#,
            ]),
            false,
        )
        .unwrap();
        assert_eq!(outcome.finish_reason.as_deref(), Some("length"));

        let other = replay(
            &chunks_of(&[
                r#"data: {"type":"response.incomplete","response":{"incomplete_details":{"reason":"content_filter"}}}"#,
            ]),
            false,
        )
        .unwrap();
        assert_eq!(other.finish_reason.as_deref(), Some("stop"));
    }

    #[test]
    fn a_failed_response_is_a_provider_error() {
        let error = replay(
            &chunks_of(&[
                r#"data: {"type":"response.failed","response":{"error":{"message":"nope"}}}"#,
            ]),
            false,
        );
        assert_eq!(error, Err(ReplayError::Provider("nope".to_owned())));

        let fallback = replay(&chunks_of(&[r#"data: {"type":"response.failed"}"#]), false);
        assert_eq!(
            fallback,
            Err(ReplayError::Provider("Model response failed.".to_owned()))
        );
    }

    #[test]
    fn a_stream_without_a_terminal_frame_is_incomplete() {
        let error = replay(
            &chunks_of(&[r#"data: {"type":"response.output_text.delta","delta":"x"}"#]),
            false,
        );
        assert_eq!(error, Err(ReplayError::Incomplete));
    }

    // ---- 出站 ----

    fn provider(extra: Value) -> Value {
        let mut base = serde_json::json!({
            "protocol": "openai-responses",
            "baseUrl": "https://api.example.com/v1",
            "model": "contract-model",
        });
        for (key, value) in extra.as_object().unwrap() {
            base[key.clone()] = value.clone();
        }
        base
    }

    #[test]
    fn system_messages_become_instructions_and_never_reach_input() {
        let messages = vec![
            serde_json::json!({ "role": "system", "content": "一" }),
            // 空串不参与拼接
            serde_json::json!({ "role": "system", "content": "" }),
            serde_json::json!({ "role": "system", "content": "二" }),
            serde_json::json!({ "role": "user", "content": "hi" }),
        ];
        assert_eq!(responses_instructions(&messages), "一\n\n二");
        let input = to_responses_input(&messages);
        assert_eq!(input.len(), 1);
        assert_eq!(
            input[0],
            serde_json::json!({ "role": "user", "content": "hi" })
        );
    }

    #[test]
    fn a_user_message_without_content_still_sends_an_empty_string() {
        let input = to_responses_input(&[serde_json::json!({ "role": "user" })]);
        assert_eq!(input[0]["content"], "");
        let nulled = to_responses_input(&[serde_json::json!({ "role": "user", "content": null })]);
        assert_eq!(nulled[0]["content"], "");
    }

    #[test]
    fn attachments_become_input_text_image_and_file_blocks() {
        let input = to_responses_input(&[serde_json::json!({
            "role": "user",
            "content": "看",
            "images": [{ "mimeType": "image/png", "data": "AAAA" }],
            "documents": [{ "name": "", "mimeType": "application/pdf", "data": "JVBERi0=" }],
        })]);
        assert_eq!(
            input[0]["content"],
            serde_json::json!([
                { "type": "input_text", "text": "看" },
                { "type": "input_image", "image_url": "data:image/png;base64,AAAA" },
                // 空名字回落到 document.pdf
                { "type": "input_file", "filename": "document.pdf", "file_data": "data:application/pdf;base64,JVBERi0=" },
            ])
        );
    }

    #[test]
    fn an_empty_user_content_sends_no_input_text_block() {
        let input = to_responses_input(&[serde_json::json!({
            "role": "user",
            "content": "",
            "images": [{ "mimeType": "image/png", "data": "AAAA" }],
        })]);
        assert_eq!(input[0]["content"].as_array().unwrap().len(), 1);
        assert_eq!(input[0]["content"][0]["type"], "input_image");
    }

    #[test]
    fn assistant_text_and_tool_calls_are_separate_items() {
        let input = to_responses_input(&[serde_json::json!({
            "role": "assistant",
            "content": "答",
            "tool_calls": [{ "id": "c1", "type": "function", "function": { "name": "f", "arguments": "{}" } }],
        })]);
        assert_eq!(input.len(), 2);
        assert_eq!(
            input[0],
            serde_json::json!({ "role": "assistant", "content": "答" })
        );
        assert_eq!(
            input[1],
            serde_json::json!({ "type": "function_call", "call_id": "c1", "name": "f", "arguments": "{}" })
        );
    }

    #[test]
    fn tool_attachments_are_split_into_a_following_user_message() {
        let input = to_responses_input(&[serde_json::json!({
            "role": "tool",
            "tool_call_id": "c1",
            "name": "read",
            "content": "结果",
            "images": [{ "mimeType": "image/png", "data": "BBBB" }],
        })]);
        assert_eq!(input.len(), 2);
        assert_eq!(
            input[0],
            serde_json::json!({ "type": "function_call_output", "call_id": "c1", "output": "结果" })
        );
        assert_eq!(
            input[1]["content"][0]["text"],
            "[Tool result attachments from read]"
        );
    }

    #[test]
    fn native_compaction_items_are_replayed_verbatim() {
        let items = serde_json::json!([{ "type": "compaction", "encrypted": "abc" }]);
        let input = to_responses_input(&[serde_json::json!({
            "role": "native_compaction",
            "content": "被压掉的历史",
            "native": { "items": items.clone() },
        })]);
        assert_eq!(serde_json::Value::Array(input), items);
    }

    #[test]
    fn the_body_key_order_is_part_of_the_contract() {
        let body = build_body(
            &provider(serde_json::json!({ "maxTokens": 4096, "reasoningEffort": "high" })),
            &[
                serde_json::json!({ "role": "system", "content": "be brief" }),
                serde_json::json!({ "role": "user", "content": "hi" }),
            ],
            &[
                serde_json::json!({ "type": "function", "function": { "name": "f", "parameters": {} } }),
            ],
            Some("none"),
            Some("24h"),
        );
        let keys: Vec<&String> = body.as_object().unwrap().keys().collect();
        assert_eq!(
            keys,
            [
                "model",
                "instructions",
                "input",
                "tools",
                "tool_choice",
                "stream",
                "store",
                "prompt_cache_retention",
                "max_output_tokens",
                "reasoning",
            ]
        );
        // 没给 incremental：显式关掉留存
        assert_eq!(body["store"], false);
        assert_eq!(body["reasoning"], serde_json::json!({ "effort": "high" }));
    }

    #[test]
    fn an_incremental_chain_sends_only_the_new_items() {
        let messages = vec![
            serde_json::json!({ "role": "user", "content": "一" }),
            serde_json::json!({ "role": "assistant", "content": "二" }),
            serde_json::json!({ "role": "user", "content": "三" }),
        ];
        let body = build_body(
            &provider(serde_json::json!({
                "incremental": { "responseId": "resp_1", "fromIndex": 2 },
            })),
            &messages,
            &[],
            None,
            None,
        );
        assert_eq!(body["input"].as_array().unwrap().len(), 1);
        assert_eq!(body["input"][0]["content"], "三");
        assert_eq!(body["previous_response_id"], "resp_1");
        assert_eq!(body["store"], true);
    }

    #[test]
    fn a_chain_head_without_a_response_id_still_stores() {
        let body = build_body(
            &provider(serde_json::json!({ "incremental": {} })),
            &[serde_json::json!({ "role": "user", "content": "hi" })],
            &[],
            None,
            None,
        );
        assert_eq!(body["store"], true);
        // 没有 previous_response_id，但仍是全量
        assert!(body.get("previous_response_id").is_none());
        assert_eq!(body["input"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn an_out_of_range_from_index_falls_back_to_the_full_input() {
        for from_index in [
            serde_json::json!(9),
            serde_json::json!(-1),
            serde_json::json!("2"),
        ] {
            let body = build_body(
                &provider(serde_json::json!({
                    "incremental": { "responseId": "resp_1", "fromIndex": from_index },
                })),
                &[serde_json::json!({ "role": "user", "content": "hi" })],
                &[],
                None,
                None,
            );
            assert_eq!(body["input"].as_array().unwrap().len(), 1);
            assert!(body.get("previous_response_id").is_none());
            // 仍然 store:true：重发的响应重新成为可续接的链首
            assert_eq!(body["store"], true);
        }
    }

    #[test]
    fn a_failed_chain_resends_the_full_input_but_keeps_store() {
        let messages = vec![
            serde_json::json!({ "role": "user", "content": "一" }),
            serde_json::json!({ "role": "user", "content": "二" }),
        ];
        let provider = provider(serde_json::json!({
            "incremental": { "responseId": "resp_1", "fromIndex": 1 },
        }));
        let full = build_body_with(&provider, &messages, &[], None, None, true);
        assert_eq!(full["input"].as_array().unwrap().len(), 2);
        assert!(full.get("previous_response_id").is_none());
        // 重发的响应重新成为可续接的链首
        assert_eq!(full["store"], true);
    }

    #[test]
    fn extra_body_overrides_in_place_and_appends_new_keys() {
        let body = build_body(
            &provider(serde_json::json!({
                "extraBody": { "model": "overridden", "enable_thinking": true },
            })),
            &[serde_json::json!({ "role": "user", "content": "hi" })],
            &[],
            None,
            None,
        );
        let keys: Vec<&String> = body.as_object().unwrap().keys().collect();
        assert_eq!(keys.first().copied(), Some(&"model".to_owned()));
        assert_eq!(keys.last().copied(), Some(&"enable_thinking".to_owned()));
        assert_eq!(body["model"], "overridden");
    }

    #[test]
    fn falsy_optional_fields_are_not_sent() {
        let body = build_body(
            &provider(serde_json::json!({
                "maxTokens": 0,
                "reasoningEffort": "",
                "promptCacheKey": "",
            })),
            &[serde_json::json!({ "role": "user", "content": "hi" })],
            &[],
            None,
            None,
        );
        for key in [
            "max_output_tokens",
            "reasoning",
            "prompt_cache_key",
            "instructions",
            "tools",
        ] {
            assert!(body.get(key).is_none(), "{key} should be absent");
        }
    }

    #[test]
    fn a_summary_of_none_is_not_sent_but_a_real_one_is() {
        let none = build_body(
            &provider(serde_json::json!({ "reasoningEffort": "low", "reasoningSummary": "none" })),
            &[],
            &[],
            None,
            None,
        );
        assert_eq!(none["reasoning"], serde_json::json!({ "effort": "low" }));
        let concise = build_body(
            &provider(
                serde_json::json!({ "reasoningEffort": "low", "reasoningSummary": "concise" }),
            ),
            &[],
            &[],
            None,
            None,
        );
        assert_eq!(
            concise["reasoning"],
            serde_json::json!({ "effort": "low", "summary": "concise" })
        );
    }

    #[test]
    fn tool_definitions_lose_the_nested_function_wrapper() {
        let tools = responses_tools(&[serde_json::json!({
            "type": "function",
            "function": { "name": "f", "description": "说明", "parameters": { "type": "object" } },
        })]);
        assert_eq!(
            tools[0],
            serde_json::json!({
                "type": "function",
                "name": "f",
                "description": "说明",
                "parameters": { "type": "object" },
            })
        );
        // 缺省的键不出现（undefined 被 JSON.stringify 丢掉）
        let bare = responses_tools(&[serde_json::json!({ "function": { "name": "g" } })]);
        assert!(bare[0].get("description").is_none());
        assert!(bare[0].get("parameters").is_none());
    }
}
