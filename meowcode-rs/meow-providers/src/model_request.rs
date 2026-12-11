//! 一次模型请求的装配：URL + 头 + 请求体 + 进度判据。
//!
//! 把已经就位的三块接成一条线：
//! - 出站请求体：`chat_completions::build_body` / `responses::build_body_with` /
//!   `anthropic_outbound::build_request`；
//! - 缓存计划：`cache_plan::resolve_cache_plan`（含一次性请求关写入）；
//! - 网络：`net::StreamRequest` / `net::Client::stream_model`。
//!
//! 与 `src/agent/provider.ts` 的 `streamChatCompletion` + `completionUrl` 以及三个 streamer
//! 各自的头部块逐条对齐。**不含发送循环**：降级阶梯与重试由调用方用 `net` 的纯函数判定后重调。

use std::collections::BTreeSet;

use serde_json::Value;

use crate::anthropic_outbound::{self, CacheLevel, DegradeState};
use crate::cache_plan::{is_one_shot_request, resolve_cache_plan, without_cache_writes};
use crate::net::{
    ANTHROPIC_VERSION, AuthFallback, AuthStyle, CONTEXT_MANAGEMENT_BETA, Headers, Protocol,
    StreamRequest, build_auth_headers, merge_extra_headers,
};
use crate::{chat_completions, responses, truthy, truthy_str};

/// `completionUrl(baseUrl, protocol)`。
///
/// 已带后缀就原样用；已带 `/vN`（含 `v1beta` 这类带后缀的）或 `/openai` 只补后缀，
/// 否则补 `/v1` + 后缀。
pub fn completion_url(base_url: &str, protocol: Protocol) -> String {
    let trimmed = base_url.trim_end_matches('/');
    let suffix = match protocol {
        Protocol::AnthropicMessages => "/messages",
        Protocol::OpenAiResponses => "/responses",
        Protocol::ChatCompletions => "/chat/completions",
    };
    if trimmed.ends_with(suffix) {
        return trimmed.to_owned();
    }
    if ends_with_version_segment(trimmed) || trimmed.to_lowercase().ends_with("/openai") {
        format!("{trimmed}{suffix}")
    } else {
        format!("{trimmed}/v1{suffix}")
    }
}

/// `/\/v\d+[a-z]*$/i`：最后一个 `/` 段是 `v` + 数字 + 可选字母。
fn ends_with_version_segment(trimmed: &str) -> bool {
    let Some(slash) = trimmed.rfind('/') else {
        return false;
    };
    let segment = trimmed[slash + 1..].to_lowercase();
    let mut chars = segment.chars();
    if chars.next() != Some('v') {
        return false;
    }
    let rest = chars.as_str();
    let digits = rest.chars().take_while(char::is_ascii_digit).count();
    if digits == 0 {
        return false;
    }
    rest[digits..].chars().all(|c| c.is_ascii_lowercase())
}

fn auth_style_of(provider: &Value) -> Option<AuthStyle> {
    match provider.get("authStyle").and_then(Value::as_str) {
        Some("none") => Some(AuthStyle::None),
        Some("api-key") => Some(AuthStyle::ApiKey),
        Some("bedrock-api-key") => Some(AuthStyle::BedrockApiKey),
        Some("bearer") => Some(AuthStyle::Bearer),
        _ => None,
    }
}

/// 三个 streamer 的头部块。
///
/// 键序与 Node 的对象字面量一致（`content-type` → 协议头 → 鉴权 → `x-session-id` →
/// `anthropic-beta`），`extraHeaders` 最后展开：同名覆盖内置但保留原位置。
///
/// `prompt_cache_key` 由调用方给：Node 侧对「一次性请求」且估算 ≥1024 token 时会丢掉它
/// （`provider.ts:568-571`），那个估算口径不在本模块里。
/// `context_editing_beta` 同理：`contextEditing` 是 streamer 的选项（不在 provider 上），
/// 且要扣掉降级记忆，调用方算好再给。
pub fn protocol_headers(
    provider: &Value,
    protocol: Protocol,
    prompt_cache_key: Option<&str>,
    context_editing_beta: bool,
) -> Headers {
    let api_key = provider.get("apiKey").and_then(Value::as_str);
    let mut base: Headers = vec![("content-type".to_owned(), "application/json".to_owned())];
    if protocol == Protocol::AnthropicMessages {
        base.push(("anthropic-version".to_owned(), ANTHROPIC_VERSION.to_owned()));
    }
    let fallback = match protocol {
        Protocol::AnthropicMessages => AuthFallback::XApiKey,
        _ => AuthFallback::Bearer,
    };
    base.extend(build_auth_headers(
        api_key,
        auth_style_of(provider),
        fallback,
    ));
    if let Some(key) = prompt_cache_key.filter(|key| !key.is_empty()) {
        base.push(("x-session-id".to_owned(), key.to_owned()));
    }
    if protocol == Protocol::AnthropicMessages && context_editing_beta {
        base.push((
            "anthropic-beta".to_owned(),
            CONTEXT_MANAGEMENT_BETA.to_owned(),
        ));
    }
    let extra: Option<Headers> =
        provider
            .get("extraHeaders")
            .and_then(Value::as_object)
            .map(|object| {
                object
                    .iter()
                    .map(|(key, value)| {
                        (key.clone(), value.as_str().unwrap_or_default().to_owned())
                    })
                    .collect()
            });
    merge_extra_headers(&base, extra.as_ref())
}

/// 装配一次请求需要的全部选项。降级相关的开关都由调用方按 `net` 的判定结果给。
#[derive(Debug, Clone, Copy)]
pub struct BuildOptions<'a> {
    pub tool_choice: Option<&'a str>,
    /// Anthropic 工具目录断点锚点（会话快照末尾）
    pub tool_cache_anchor: Option<usize>,
    /// `cacheMode === "prefix-reuse"`：压缩摘要复用主前缀
    pub prefix_reuse: bool,
    pub context_editing: Option<&'a Value>,
    /// `promptCacheKey`（调用方已按一次性请求规则决定要不要给）
    pub prompt_cache_key: Option<&'a str>,
    /// chat：400 降级记忆的三个开关
    pub include_usage: bool,
    pub include_parallel: bool,
    pub include_cache_key: bool,
    /// responses：链失效后的全量重发
    pub force_full: bool,
    /// anthropic：降级记忆的当前状态
    pub degrade: DegradeState,
    /// anthropic：网关是否已降级到 2 断点档（影响缓存计划）
    pub gateway_minimal: bool,
}

impl Default for BuildOptions<'_> {
    fn default() -> Self {
        Self {
            tool_choice: None,
            tool_cache_anchor: None,
            prefix_reuse: false,
            context_editing: None,
            prompt_cache_key: None,
            include_usage: true,
            include_parallel: true,
            include_cache_key: true,
            force_full: false,
            degrade: DegradeState {
                cache_level: CacheLevel::Full,
                use_thinking: false,
                history_thinking_stripped: false,
                context_editing_on: false,
            },
            gateway_minimal: false,
        }
    }
}

/// 装配一次出站请求：URL + 头 + 请求体。
pub fn build_stream_request(
    provider: &Value,
    messages: &[Value],
    tools: &[Value],
    options: &BuildOptions<'_>,
) -> StreamRequest {
    let protocol = Protocol::parse(provider.get("protocol").and_then(Value::as_str));
    let base_url = provider
        .get("baseUrl")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let url = completion_url(base_url, protocol);
    let headers = protocol_headers(
        provider,
        protocol,
        options.prompt_cache_key,
        options.degrade.context_editing_on && options.context_editing.is_some(),
    );

    // 一次性请求（无工具、无 assistant/tool 轮、user ≤1）永远读不回：关掉全部写入
    let one_shot = !options.prefix_reuse && is_one_shot_request(messages, tools);
    let plan = resolve_cache_plan(provider, options.gateway_minimal);
    let plan = if one_shot {
        without_cache_writes(&plan)
    } else {
        plan
    };

    let body = match protocol {
        Protocol::ChatCompletions => chat_completions::build_body(
            provider,
            messages,
            tools,
            options.tool_choice,
            options.include_usage,
            options.include_parallel,
            options.include_cache_key,
        ),
        Protocol::OpenAiResponses => responses::build_body_with(
            provider,
            messages,
            tools,
            options.tool_choice,
            plan.retention,
            options.force_full,
        ),
        Protocol::AnthropicMessages => {
            anthropic_outbound::build_request(&anthropic_outbound::Request {
                provider,
                url: &url,
                messages,
                tools,
                tool_choice: options.tool_choice,
                tool_cache_anchor: options.tool_cache_anchor,
                prefix_reuse: options.prefix_reuse,
                context_editing: options.context_editing,
                plan: &plan,
                state: options.degrade,
            })
        }
    };
    StreamRequest::post(url, headers, body)
}

/// 进度判据：`on_frame(data)` 返回 `true` = 这一帧产出了新内容。
///
/// 它决定三个预算怎么续（首帧 → 空闲、无进展上限），所以必须与各 streamer 的 handler
/// 逐条对齐——metadata / usage / ping 都不算进展。
pub struct ProgressTracker {
    protocol: Protocol,
    /// anthropic：已开始的 `tool_use` 块 index
    tool_use_indices: BTreeSet<i64>,
    /// responses：已注册的 `function_call` 数（`[...values()].at(-1)` 是否存在）
    responses_calls: usize,
}

impl ProgressTracker {
    pub fn new(protocol: Protocol) -> Self {
        Self {
            protocol,
            tool_use_indices: BTreeSet::new(),
            responses_calls: 0,
        }
    }

    pub fn on_frame(&mut self, data: &str) -> bool {
        // `[DONE]` 与解析不了的帧都不算进展
        let Ok(chunk) = serde_json::from_str::<Value>(data) else {
            return false;
        };
        match self.protocol {
            Protocol::ChatCompletions => chat_progressed(&chunk),
            Protocol::AnthropicMessages => self.anthropic_progressed(&chunk),
            Protocol::OpenAiResponses => self.responses_progressed(&chunk),
        }
    }

    fn anthropic_progressed(&mut self, chunk: &Value) -> bool {
        let kind = chunk
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if kind == "content_block_start" {
            if chunk
                .get("content_block")
                .and_then(|block| block.get("type"))
                .and_then(Value::as_str)
                == Some("tool_use")
            {
                self.tool_use_indices.insert(index_of(chunk));
            }
            return false;
        }
        if kind != "content_block_delta" {
            return false;
        }
        let delta = chunk.get("delta");
        let delta_kind = delta
            .and_then(|delta| delta.get("type"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        match delta_kind {
            // 思考内容增量
            "thinking_delta" => truthy(delta.and_then(|delta| delta.get("thinking"))),
            "text_delta" => truthy(delta.and_then(|delta| delta.get("text"))),
            // 工具参数增量：只有对应 tool_use 块已经开过才算进展
            "input_json_delta" => {
                truthy(delta.and_then(|delta| delta.get("partial_json")))
                    && self.tool_use_indices.contains(&index_of(chunk))
            }
            _ => false,
        }
    }

    fn responses_progressed(&mut self, chunk: &Value) -> bool {
        let kind = chunk
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let has_delta = || truthy(chunk.get("delta"));
        match kind {
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                has_delta()
            }
            "response.output_text.delta" => has_delta(),
            "response.output_item.added" | "response.output_item.done" => {
                let item_kind = chunk
                    .get("item")
                    .and_then(|item| item.get("type"))
                    .and_then(Value::as_str);
                if item_kind == Some("reasoning") {
                    return true;
                }
                if item_kind == Some("function_call") {
                    self.responses_calls += 1;
                }
                false
            }
            "response.completed" | "response.incomplete" => {
                // 终态 output 兜底：部分网关不流 added/delta，只在 completed 里给完整调用
                self.responses_calls += chunk
                    .get("response")
                    .and_then(|response| response.get("output"))
                    .and_then(Value::as_array)
                    .map(|items| {
                        items
                            .iter()
                            .filter(|item| {
                                item.get("type").and_then(Value::as_str) == Some("function_call")
                            })
                            .count()
                    })
                    .unwrap_or_default();
                false
            }
            // 参数增量只作用在「最后一个插入的」调用上：没有调用就不算进展
            "response.function_call_arguments.delta" => has_delta() && self.responses_calls > 0,
            _ => false,
        }
    }
}

fn index_of(chunk: &Value) -> i64 {
    chunk
        .get("index")
        .and_then(Value::as_f64)
        .map(|index| index as i64)
        .unwrap_or_default()
}

/// chat 的 `progressed`：思考增量 / 正文增量 / 任一工具参数增量。
fn chat_progressed(chunk: &Value) -> bool {
    let delta = chunk
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|choices| choices.first())
        .and_then(|choice| choice.get("delta"));
    let Some(delta) = delta else {
        return false;
    };
    // `delta?.reasoning_content ?? delta?.reasoning`：`??` 只在 null/缺省时往后走
    let thinking = match delta.get("reasoning_content") {
        Some(value) if !value.is_null() => Some(value),
        _ => delta.get("reasoning"),
    };
    if truthy(thinking) || truthy(delta.get("content")) {
        return true;
    }
    delta
        .get("tool_calls")
        .and_then(Value::as_array)
        .is_some_and(|calls| {
            calls.iter().any(|call| {
                truthy(
                    call.get("function")
                        .and_then(|function| function.get("arguments")),
                )
            })
        })
}

/// `promptCacheKey` 的默认取值（不做一次性请求的 token 阈值判定）。
pub fn prompt_cache_key_of(provider: &Value) -> Option<&str> {
    truthy_str(provider.get("promptCacheKey"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn provider(extra: Value) -> Value {
        let mut base = json!({ "baseUrl": "https://api.example.com/v1", "model": "m" });
        for (key, value) in extra.as_object().unwrap() {
            base[key.clone()] = value.clone();
        }
        base
    }

    #[test]
    fn the_url_appends_the_protocol_suffix() {
        let chat = Protocol::ChatCompletions;
        assert_eq!(
            completion_url("https://api.example.com/v1", chat),
            "https://api.example.com/v1/chat/completions"
        );
        // 没带 /vN：补 /v1
        assert_eq!(
            completion_url("https://api.example.com", chat),
            "https://api.example.com/v1/chat/completions"
        );
        // 已带后缀：原样
        assert_eq!(
            completion_url("https://api.example.com/v1/chat/completions", chat),
            "https://api.example.com/v1/chat/completions"
        );
        // 尾部斜杠先剥掉
        assert_eq!(
            completion_url("https://api.example.com/v1/", chat),
            "https://api.example.com/v1/chat/completions"
        );
        // v1beta 这类带后缀的版本段：只补后缀，不再插 /v1
        assert_eq!(
            completion_url("https://gw.example.com/v1beta/openai", chat),
            "https://gw.example.com/v1beta/openai/chat/completions"
        );
        assert_eq!(
            completion_url("https://api.anthropic.com", Protocol::AnthropicMessages),
            "https://api.anthropic.com/v1/messages"
        );
        assert_eq!(
            completion_url("https://api.openai.com/v1", Protocol::OpenAiResponses),
            "https://api.openai.com/v1/responses"
        );
    }

    #[test]
    fn headers_keep_the_node_key_order() {
        let chat = protocol_headers(&provider(json!({})), Protocol::ChatCompletions, None, false);
        assert_eq!(
            chat,
            vec![("content-type".to_owned(), "application/json".to_owned())]
        );

        let anthropic = protocol_headers(
            &provider(json!({ "apiKey": "k", "promptCacheKey": "affinity-1" })),
            Protocol::AnthropicMessages,
            Some("affinity-1"),
            false,
        );
        assert_eq!(
            anthropic,
            vec![
                ("content-type".to_owned(), "application/json".to_owned()),
                ("anthropic-version".to_owned(), ANTHROPIC_VERSION.to_owned()),
                ("x-api-key".to_owned(), "k".to_owned()),
                ("x-session-id".to_owned(), "affinity-1".to_owned()),
            ]
        );
    }

    #[test]
    fn extra_headers_override_in_place_and_append() {
        let headers = protocol_headers(
            &provider(json!({
                "extraHeaders": { "content-type": "application/x-www-form-urlencoded", "x-custom": "1" },
            })),
            Protocol::ChatCompletions,
            None,
            false,
        );
        // 同名键覆盖但保留原位置；新键追加在末尾
        assert_eq!(headers[0].0, "content-type");
        assert_eq!(headers[0].1, "application/x-www-form-urlencoded");
        assert_eq!(headers.last().unwrap().0, "x-custom");
    }

    #[test]
    fn the_context_editing_beta_only_goes_out_on_anthropic() {
        let with_editing = provider(json!({ "protocol": "anthropic-messages" }));
        let on = protocol_headers(&with_editing, Protocol::AnthropicMessages, None, true);
        assert!(on.iter().any(|(key, _)| key == "anthropic-beta"));
        // 关掉就不发
        let off = protocol_headers(&with_editing, Protocol::AnthropicMessages, None, false);
        assert!(!off.iter().any(|(key, _)| key == "anthropic-beta"));
        // 其它协议不发
        let chat = protocol_headers(&with_editing, Protocol::ChatCompletions, None, true);
        assert!(!chat.iter().any(|(key, _)| key == "anthropic-beta"));
    }

    #[test]
    fn chat_progress_needs_real_content() {
        let mut tracker = ProgressTracker::new(Protocol::ChatCompletions);
        assert!(tracker.on_frame(r#"{"choices":[{"delta":{"content":"x"}}]}"#));
        assert!(tracker.on_frame(r#"{"choices":[{"delta":{"reasoning_content":"想"}}]}"#));
        assert!(tracker.on_frame(
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{"}}]}}]}"#
        ));
        // metadata / usage / 空增量都不算
        assert!(!tracker.on_frame(r#"{"choices":[{"delta":{}}]}"#));
        assert!(!tracker.on_frame(r#"{"choices":[{"delta":{"content":""}}]}"#));
        assert!(!tracker.on_frame(r#"{"usage":{"prompt_tokens":1}}"#));
        assert!(!tracker.on_frame("not json"));
        assert!(!tracker.on_frame("[DONE]"));
    }

    #[test]
    fn anthropic_tool_arguments_only_count_after_the_block_started() {
        let mut tracker = ProgressTracker::new(Protocol::AnthropicMessages);
        // 还没有 tool_use 块：参数增量不算进展
        assert!(!tracker.on_frame(
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{"}}"#
        ));
        // 开块本身只登记，不算进展
        assert!(!tracker.on_frame(
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"c1","name":"f"}}"#
        ));
        assert!(tracker.on_frame(
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{"}}"#
        ));
        // 文本 / 思考增量不需要先开块
        assert!(tracker.on_frame(
            r#"{"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"x"}}"#
        ));
        assert!(tracker.on_frame(
            r#"{"type":"content_block_delta","index":1,"delta":{"type":"thinking_delta","thinking":"想"}}"#
        ));
        // 签名增量不算进展
        assert!(!tracker.on_frame(
            r#"{"type":"content_block_delta","index":1,"delta":{"type":"signature_delta","signature":"s"}}"#
        ));
    }

    #[test]
    fn responses_arguments_only_count_after_a_call_was_registered() {
        let mut tracker = ProgressTracker::new(Protocol::OpenAiResponses);
        assert!(
            !tracker.on_frame(r#"{"type":"response.function_call_arguments.delta","delta":"{"}"#)
        );
        // 注册调用本身不算进展
        assert!(!tracker.on_frame(
            r#"{"type":"response.output_item.added","item":{"type":"function_call","call_id":"c1","name":"f"}}"#
        ));
        assert!(
            tracker.on_frame(r#"{"type":"response.function_call_arguments.delta","delta":"{"}"#)
        );
        // reasoning item 本身算进展（长时间思考不能被无进展上限误杀）
        assert!(
            tracker
                .on_frame(r#"{"type":"response.output_item.added","item":{"type":"reasoning"}}"#)
        );
        assert!(tracker.on_frame(r#"{"type":"response.reasoning_text.delta","delta":"x"}"#));
        assert!(tracker.on_frame(r#"{"type":"response.output_text.delta","delta":"x"}"#));
        // 终态帧不算进展
        assert!(!tracker.on_frame(r#"{"type":"response.completed","response":{"id":"r1"}}"#));
    }

    #[test]
    fn a_terminal_output_fallback_registers_calls_for_later_deltas() {
        let mut tracker = ProgressTracker::new(Protocol::OpenAiResponses);
        assert!(!tracker.on_frame(
            r#"{"type":"response.completed","response":{"output":[{"type":"function_call","call_id":"c1"}]}}"#
        ));
        assert!(
            tracker.on_frame(r#"{"type":"response.function_call_arguments.delta","delta":"{"}"#)
        );
    }

    #[test]
    fn a_one_shot_request_drops_every_cache_write() {
        let messages = vec![json!({ "role": "user", "content": "hi" })];
        let request = build_stream_request(
            &provider(json!({
                "protocol": "anthropic-messages",
                "baseUrl": "https://api.anthropic.com",
                "model": "claude-sonnet-4-5",
            })),
            &messages,
            &[],
            &BuildOptions::default(),
        );
        let body = request.body.to_string();
        assert!(!body.contains("cache_control"), "{body}");
    }
}
