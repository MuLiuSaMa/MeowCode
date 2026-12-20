//! 回合与 `meow-context` 压缩层之间的适配：溢出判定、摘要请求、压缩点落盘与消息重建。
//!
//! 对应 Node 的四段代码，顺序与条件逐条对齐：
//!
//! | 时机 | Node | 这里 |
//! |---|---|---|
//! | 请求失败 | `agent-loop.ts:455` 的 `isContextOverflow` + 误判护栏 | [`is_context_overflow`] / [`overflow_floor`] |
//! | 溢出升级 | `runtime.ts:7478` `escalateOnOverflow` → `performCompaction` | [`perform`] |
//! | 摘要请求 | `compaction.ts:184` `createCompactionSummary` | `create_summary` |
//! | 落盘 + 重建 | `runtime.ts:7940` `commitCompaction` | `commit` |
//!
//! 触发点不是「请求前预估」：Node 每轮先裁剪（[`crate::context_hook::prepare_request`]），
//! 裁完仍放不下就抛 `PromptTooLargeError` 直接失败；**压缩只在服务商把请求判成上下文溢出
//! 之后发生**，生成摘要后再把重建后的消息重发一次。本批次不做溢出降级梯的
//! stage 0.5/1/2（投影 / 抽尾 spill / 工具纪要）：抽尾已经由轮首 `trimMessages` 每轮做过，
//! 投影与纪要属于后续批次；溢出直接进 stage 3 的全量摘要。
//!
//! # 未接的部分（与 Node 的偏差，逐条列出）
//!
//! - **服务端原生压缩**（`tryNativeCompaction` / `native_compaction` 回放）：本批次不接，
//!   一律走本地摘要；
//! - **后台预热 / 主动压缩**（`maybeStartCompactionWarmup` / `maybeProactiveCompaction`）：
//!   那是回合之间（`recordUsage` 之后）的路径，不属于回合循环；
//! - **熔断**（`localCompactionFailures` / `compactionCooldownUntil`）：计数器挂在 runtime
//!   上跨回合累计，本批次只做单次失败 → 零模型兜底（`emergency`）；
//! - 语色中性化（`neutralizePersona`）：宿主没有这个开关，恒为 `false`。

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::OnceLock;

use meow_context::budget::clamp_output_tokens;
use meow_context::compaction::{
    ContextUsageAnchor, UsageSource, compaction_trigger_tokens, estimate_context_tokens,
};
use meow_context::compaction::{
    build_summary_request_messages, compaction_summary_max_tokens, compaction_system_prompt,
    extract_compaction_summary, fit_summary_input,
};
use meow_context::estimate::{estimate_messages_tokens, estimate_tool_definitions_tokens};
use meow_context::js;
use meow_context::messages::{build_message_units, repair_tool_pairs};
use meow_context::trim::trim_messages;
use meow_events::{
    CompactionCompleted, CompactionFailed, CompactionStarted, CompactionWarmup,
    CompactionWarmupPhase, EventPayload, MeowEvent,
};
use meow_protocol::{StreamOutcome, TokenUsage};
use meow_providers::model_request::{BuildOptions, build_stream_request};
use meow_providers::net::{Client, NetError, Protocol, SendOptions};
use meow_session::json::{JsObject, JsValue};
use regex::Regex;
use serde_json::{Map, Number, Value};

use crate::session_log::SessionLog;
use crate::turn::TurnHost;

/// 压缩时逐字保留的近期对话 token 预算（↔ `COMPACTION_KEEP_RECENT_TOKENS`）。
///
/// 实际保留量由 [`recent_kept_messages`] 按不可拆单元从最新往回消耗，小窗口按 20% 收缩。
pub const COMPACTION_KEEP_RECENT_TOKENS: f64 = 20_000.0;

/// 复用前缀路径的余量：`估算 + 摘要输出 + 1024 <= 窗口`。
const SUMMARY_REUSE_SAFETY_TOKENS: f64 = 1_024.0;

/// `provider.contextWindow ?? 48_000`（摘要侧）。
const SUMMARY_DEFAULT_WINDOW: f64 = 48_000.0;

/// `provider.contextWindow ?? 32_000`（压缩后重建消息的裁剪）。
const REBUILT_DEFAULT_WINDOW: f64 = 32_000.0;

/// 压缩点的衔接语：压缩后模型最常见的两个退化动作是复述进展或提前收工。
const CONTINUE_NOTE: &str = "Runtime context: the conversation was compacted into the handoff summary above. Continue the work seamlessly — do not recap finished steps, do not re-read files the summary already covers, and do not stop early.";

/// 零模型兜底的替代摘要：模型必须知道「历史是被丢弃而不是被总结」。
pub const HISTORY_DROPPED_SUMMARY: &str = "[meowcode] Earlier history was dropped without a summary because the context window was exhausted. The plan snapshot and the touched-file list below are current; re-read any file you need instead of assuming what it contains.";

const EMPTY_SUMMARY_ERROR: &str = "Context compaction produced an empty summary.";

// ---------------------------------------------------------------------------
// 溢出判定（`compaction.ts` 的 isContextOverflow / matchesOverflow）
// ---------------------------------------------------------------------------

/// 误报排除：这些措辞是参数配置问题或限流，压缩输入救不了，绝不能当成上下文溢出。
const OVERFLOW_EXCLUSIONS: [&str; 6] = [
    r"(?i)rate limit",
    r"(?i)too many requests",
    r"(?i)max[_ ]tokens (?:must|should) be (?:less|no more|smaller|at most)",
    r"(?i)max[_ ]tokens.*exceed",
    r"(?i)max[_ ]tokens.*too (?:large|high|big)",
    r"(?i)invalid max[_ ]tokens",
];

/// 各家服务商「输入超过上下文窗口」的典型措辞（↔ `OVERFLOW_PATTERNS`）。
const OVERFLOW_PATTERNS: [&str; 25] = [
    r"(?i)prompt (?:is )?too long",
    r"(?i)prompt 超长",
    r"(?i)input is too long for requested model",
    r"(?i)exceed(?:s|ed)? (?:this model'?s? |the |model'?s )?context window",
    r"(?i)context window (?:is )?exceeded",
    r"(?i)exceeded this model context window limit",
    r"(?i)maximum context length is \d+ tokens?",
    r"(?i)input token count.*exceed",
    r"(?i)number of input tokens exceeds",
    r"(?i)maximum prompt length is \d+",
    r"(?i)reduce the length of (?:the )?messages",
    r"(?i)requested input length \d+ exceeds maximum input length",
    r"(?i)input length.*exceeds.*context length",
    r"(?i)context[_ ]length[_ ]exceeded",
    r"(?i)model_context_window_exceeded",
    r"(?i)context length is only \d+ tokens",
    r"(?i)greater than the context length",
    r"(?i)exceeds the (?:maximum |model'?s )?allowed input length",
    r"(?i)tokens in request more than max tokens allowed",
    r"(?i)too many input tokens",
    r"(?i)token limit exceeded",
    r"(?i)context window exceeds limit",
    r"(?i)exceeded model token limit",
    r"(?i)exceeds the available context size",
    r"(?i)request_too_large",
];

/// 「网关不认识复用请求的字段」才值得回退到专用摘要路径（↔ `isCacheReuseMismatch`）：
/// 网络错误 / 5xx / 限流对两条路径同样致命，再发一次只是多烧一份输入。
const CACHE_REUSE_MISMATCH: &str = r"(?i)tool_choice|cache_control|prompt.?cach|unknown.*(?:field|parameter)|invalid.*(?:field|parameter)";

fn compile_patterns(patterns: &[&str]) -> Vec<Regex> {
    patterns
        .iter()
        .map(|pattern| Regex::new(pattern).expect("溢出判定正则写错了"))
        .collect()
}

fn overflow_exclusions() -> &'static [Regex] {
    static PATTERNS: OnceLock<Vec<Regex>> = OnceLock::new();
    PATTERNS.get_or_init(|| compile_patterns(&OVERFLOW_EXCLUSIONS))
}

fn overflow_patterns() -> &'static [Regex] {
    static PATTERNS: OnceLock<Vec<Regex>> = OnceLock::new();
    PATTERNS.get_or_init(|| compile_patterns(&OVERFLOW_PATTERNS))
}

fn cache_reuse_mismatch_pattern() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| Regex::new(CACHE_REUSE_MISMATCH).expect("复用失配正则写错了"))
}

/// `matchesOverflow(text)`：先排除误报措辞，再正面匹配。
pub fn matches_overflow(text: &str) -> bool {
    if overflow_exclusions()
        .iter()
        .any(|pattern| pattern.is_match(text))
    {
        return false;
    }
    overflow_patterns()
        .iter()
        .any(|pattern| pattern.is_match(text))
}

/// `isContextOverflow(error)`：413 直接算；`ProviderRequestError` 看 body；其它看 message。
pub fn is_context_overflow(error: &NetError) -> bool {
    match error {
        NetError::Request { status, body } => *status == 413 || matches_overflow(body),
        other => matches_overflow(&other.to_string()),
    }
}

/// 溢出误判护栏的下限：`max(4096, min(窗口 × 0.2, 32768))`。
///
/// 声明了窗口但输入远小于它时，「溢出」多半是参数被拒的措辞撞上了关键词 ——
/// 压缩救不了还白丢历史，直接把真实错误抛出去。
pub fn overflow_floor(context_window: f64) -> f64 {
    js::max(4096.0, js::min(context_window * 0.2, 32_768.0))
}

// ---------------------------------------------------------------------------
// 会话投影（`SessionStore.buildEffectiveMessages` / `recentKeptMessages`）
// ---------------------------------------------------------------------------

fn entry_type(entry: &Value) -> Option<&str> {
    entry.get("type").and_then(Value::as_str)
}

fn role(message: &Value) -> Option<&str> {
    message.get("role").and_then(Value::as_str)
}

fn string_field<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

fn entry_to_value(entry: &JsValue) -> Option<Value> {
    let text = entry.stringify()?;
    serde_json::from_str(&text).ok()
}

fn js_entries(entries: &[JsValue]) -> Vec<Value> {
    entries.iter().filter_map(entry_to_value).collect()
}

fn user_message(content: String) -> Value {
    let mut object = Map::new();
    object.insert("role".to_owned(), Value::String("user".to_owned()));
    object.insert("content".to_owned(), Value::String(content));
    Value::Object(object)
}

/// `findLastSummaryIndex`：最后一个 `compaction_summary` / `native_compaction`。
fn find_last_summary_index(entries: &[Value]) -> Option<usize> {
    entries.iter().rposition(|entry| {
        matches!(
            entry_type(entry),
            Some("compaction_summary") | Some("native_compaction")
        )
    })
}

/// `toolDigestOverrides`：后写的 `tool_digest` 覆盖先写的。
fn tool_digest_overrides(entries: &[Value]) -> BTreeMap<String, String> {
    let mut overrides = BTreeMap::new();
    for entry in entries {
        if entry_type(entry) != Some("tool_digest") {
            continue;
        }
        let Some(digests) = entry.get("digests").and_then(Value::as_array) else {
            continue;
        };
        for item in digests {
            let (Some(call_id), Some(digest)) =
                (string_field(item, "callId"), string_field(item, "digest"))
            else {
                continue;
            };
            overrides.insert(call_id.to_owned(), digest.to_owned());
        }
    }
    overrides
}

/// `applyToolDigests`：只换 tool 消息的 content（`[summarized] …`），不动配对。
fn apply_tool_digests(messages: Vec<Value>, overrides: &BTreeMap<String, String>) -> Vec<Value> {
    if overrides.is_empty() {
        return messages;
    }
    messages
        .into_iter()
        .map(|message| {
            if role(&message) != Some("tool") {
                return message;
            }
            let Some(digest) =
                string_field(&message, "tool_call_id").and_then(|id| overrides.get(id))
            else {
                return message;
            };
            let mut message = message;
            if let Value::Object(object) = &mut message {
                object.insert(
                    "content".to_owned(),
                    Value::String(format!("[summarized] {digest}")),
                );
                object.remove("images");
            }
            message
        })
        .collect()
}

/// `stripThinkingBefore`：剥掉 `keep_from` 之前的 `anthropic_thinking`（整键移除）。
fn strip_thinking_before(mut messages: Vec<Value>, keep_from: usize) -> Vec<Value> {
    if keep_from == 0 {
        return messages;
    }
    for (index, message) in messages.iter_mut().enumerate() {
        if index >= keep_from || role(message) != Some("assistant") {
            continue;
        }
        if let Value::Object(object) = message {
            object.remove("anthropic_thinking");
        }
    }
    messages
}

/// `session.effectiveMessages`：最后一个压缩点之后的投影（摘要载体 + 保留段 + 后续条目）。
///
/// 只重建压缩/回放真正读到的字段：摘要载体的正文、保留段的 thinking 切点、`context_note`
/// 的正文与工具纪要替换。`repairToolPairs` 最后无条件执行（配对完整性决定请求能不能发）。
pub fn effective_messages(entries: &[JsValue]) -> Vec<Value> {
    let entries = js_entries(entries);
    let last_summary = find_last_summary_index(&entries);
    // 没有压缩点时从头回放（Node 的 `startIndex = -1`，`slice(startIndex + 1)` 就是 slice(0)）；
    // 有压缩点时跳过后那条摘要条目本身。
    let resume_at = last_summary.map(|index| index + 1).unwrap_or(0);
    let mut messages: Vec<Value> = Vec::new();

    if let Some(index) = last_summary {
        let summary = &entries[index];
        match entry_type(summary) {
            Some("compaction_summary") => {
                let text = string_field(summary, "summary").unwrap_or_default();
                messages.push(user_message(format!(
                    "Earlier conversation summary:\n{text}"
                )));
                let keep = summary
                    .get("keepRecentMessages")
                    .map(js::to_number)
                    .unwrap_or(0.0);
                if keep > 0.0 {
                    let before: Vec<Value> = entries[..index]
                        .iter()
                        .filter(|entry| entry_type(entry) == Some("message"))
                        .filter_map(|entry| entry.get("message").cloned())
                        .collect();
                    let start_index = before.len().saturating_sub(keep as usize);
                    let retained = before[start_index..].to_vec();
                    let boundary = summary
                        .get("thinkingKeepFromRetained")
                        .map(js::to_number)
                        .unwrap_or(0.0);
                    messages.extend(strip_thinking_before(retained, boundary.max(0.0) as usize));
                }
            }
            Some("native_compaction") => {
                let text = string_field(summary, "summary")
                    .filter(|text| !text.is_empty())
                    .unwrap_or(
                        "Earlier conversation history was compacted server-side by the provider.",
                    );
                let mut object = Map::new();
                object.insert(
                    "role".to_owned(),
                    Value::String("native_compaction".to_owned()),
                );
                object.insert("content".to_owned(), Value::String(text.to_owned()));
                if let Some(native) = summary.get("native") {
                    object.insert("native".to_owned(), native.clone());
                }
                messages.push(Value::Object(object));
            }
            _ => {}
        }
    }

    for entry in entries.iter().skip(resume_at) {
        match entry_type(entry) {
            Some("message") => {
                if let Some(message) = entry.get("message") {
                    messages.push(message.clone());
                }
            }
            Some("context_note") => messages.push(user_message(
                string_field(entry, "content")
                    .unwrap_or_default()
                    .to_owned(),
            )),
            _ => {}
        }
    }

    let overrides = tool_digest_overrides(&entries);
    repair_tool_pairs(&apply_tool_digests(messages, &overrides))
}

/// `session.recentKeptMessages`：从有效历史尾部按不可拆单元消耗保留预算。
///
/// 返回空数组 = 整个有效历史都在预算内（没有可摘要的旧历史，退回全量摘要）。
pub fn recent_kept_messages(
    entries: &[JsValue],
    tokens: f64,
    context_window: Option<f64>,
) -> Vec<Value> {
    let messages = effective_messages(entries);
    if messages.is_empty() {
        return Vec::new();
    }
    let window = context_window.filter(|window| *window > 0.0);
    let budget = match window {
        // 小窗口自适应：保留预算不超过窗口的 20%，至少 2000
        Some(window) => js::max(2_000.0, js::min(tokens, (window * 0.2).floor())),
        None => tokens,
    };
    let units = build_message_units(&messages);
    let mut kept: Vec<Vec<Value>> = Vec::new();
    let mut used = 0.0;
    for unit in units.iter().rev() {
        let cost = estimate_messages_tokens(unit);
        // 最新单元即使单独超预算也保留：最后一条 user 回合必须逐字在场
        if used + cost > budget && !kept.is_empty() {
            break;
        }
        kept.insert(0, unit.clone());
        used += cost;
    }
    if kept.len() >= units.len() {
        return Vec::new();
    }
    kept.concat()
}

// ---------------------------------------------------------------------------
// 摘要请求（`createCompactionSummary`）
// ---------------------------------------------------------------------------

/// `provider.contextWindow ?? default`，保留 `null` / 缺省与 0 的区别。
fn context_window_or(provider: &Value, default: f64) -> f64 {
    match provider.get("contextWindow") {
        None | Some(Value::Null) => default,
        Some(value) => js::to_number(value),
    }
}

/// `provider.contextWindow`（`undefined` / `null` / `0` / NaN → `None`）。
pub fn provider_context_window(provider: &Value) -> Option<f64> {
    let window = provider.get("contextWindow").map(js::to_number)?;
    (!window.is_nan() && window != 0.0).then_some(window)
}

/// `utilityProvider(provider, summaryMaxTokens, "compaction")`：
/// `{ ...provider, maxTokens, reasoningEffort: undefined, thinkingBudget: undefined }`。
pub(crate) fn utility_provider(provider: &Value, max_tokens: f64) -> Value {
    let mut provider = provider.clone();
    if let Value::Object(object) = &mut provider {
        object.insert("maxTokens".to_owned(), js_number(max_tokens));
        // `undefined` 在 JSON 里整键消失
        object.remove("reasoningEffort");
        object.remove("thinkingBudget");
    }
    provider
}

/// `{ ...provider, maxTokens }`：JS 的 number 没有整数/浮点之分，2048 不能写成 `2048.0`。
fn js_number(value: f64) -> Value {
    if value.is_finite() && value.fract() == 0.0 && value.abs() <= 9_007_199_254_740_992.0 {
        Value::Number(Number::from(value as i64))
    } else {
        js::number_value(value)
    }
}

fn prompt_caching_disabled(provider: &Value) -> bool {
    matches!(provider.get("promptCaching"), Some(Value::Bool(false)))
}

fn is_cache_reuse_mismatch(error: &NetError) -> bool {
    let NetError::Request { status, body } = error else {
        return false;
    };
    *status == 400 && cache_reuse_mismatch_pattern().is_match(body)
}

/// 一次辅助请求（纪要等）：无工具、无 tool_choice、不复用前缀。
pub(crate) async fn send_utility_request(
    client: &Client,
    provider: &Value,
    messages: &[Value],
    tools: &[Value],
) -> Result<StreamOutcome, NetError> {
    send_summary_request(client, provider, messages, tools, None, false).await
}

async fn send_summary_request(
    client: &Client,
    provider: &Value,
    messages: &[Value],
    tools: &[Value],
    tool_choice: Option<&str>,
    prefix_reuse: bool,
) -> Result<StreamOutcome, NetError> {
    let protocol = Protocol::parse(provider.get("protocol").and_then(Value::as_str));
    let request = build_stream_request(
        provider,
        messages,
        tools,
        &BuildOptions {
            tool_choice,
            prefix_reuse,
            ..BuildOptions::default()
        },
    );
    client
        .stream_model(
            &request,
            protocol,
            false,
            &SendOptions::default(),
            &mut |_frame| false,
        )
        .await
}

/// 摘要请求的 usage：`{ ...usage, source: "compaction", turnId?, providerId, model }`。
pub(crate) fn utility_usage_entry(
    usage: &TokenUsage,
    turn_id: Option<&str>,
    provider_id: &str,
    model: &str,
) -> JsValue {
    let mut object = JsObject::new();
    if let Some(value) = usage.input_tokens {
        object.set("inputTokens", JsValue::number(value as f64));
    }
    if let Some(value) = usage.uncached_input_tokens {
        object.set("uncachedInputTokens", JsValue::number(value as f64));
    }
    if let Some(value) = usage.output_tokens {
        object.set("outputTokens", JsValue::number(value as f64));
    }
    if let Some(value) = usage.cache_read_tokens {
        object.set("cacheReadTokens", JsValue::number(value as f64));
    }
    if let Some(value) = usage.cache_write_tokens {
        object.set("cacheWriteTokens", JsValue::number(value as f64));
    }
    object.set("source", JsValue::from("compaction"));
    if let Some(turn_id) = turn_id {
        object.set("turnId", JsValue::from(turn_id));
    }
    object.set("providerId", JsValue::from(provider_id));
    object.set("model", JsValue::from(model));
    JsValue::Object(object)
}

/// `performCompaction` 的一次输入。
pub struct CompactionRequest<'a> {
    pub session_id: &'a str,
    pub turn_id: Option<&'a str>,
    /// 主 provider（未钳制 `maxTokens` 的原始配置）
    pub provider: &'a Value,
    pub tools: &'a [Value],
    /// `this.systemMessages()`
    pub system_messages: &'a [Value],
    /// 本轮循环里的消息（含 system）：复用前缀路径按整段发
    pub messages: &'a [Value],
    pub reason: &'a str,
    /// 溢出触发时为 `true`：摘要失败可以退到零模型兜底
    pub allow_emergency: bool,
}

/// 生成摘要（↔ `createCompactionSummary`）：先试复用主前缀，不行再走专用降级梯。
async fn create_summary(
    host: &mut dyn TurnHost,
    log: &mut SessionLog<'_>,
    request: &CompactionRequest<'_>,
    provider: &Value,
    messages_to_summarize: &[Value],
) -> Result<String, String> {
    let window = context_window_or(provider, SUMMARY_DEFAULT_WINDOW);
    // 请求体的 max_tokens 必须和裁剪预留一致，否则输入 + 输出会超窗
    let summary_max =
        compaction_summary_max_tokens(Some(window), provider.get("maxTokens").map(js::to_number));
    let utility = utility_provider(provider, summary_max);
    let provider_id = string_field(provider, "id").unwrap_or_default();
    let model = string_field(provider, "model").unwrap_or_default();
    let client = host.client();

    let mut record_usage = |outcome: &StreamOutcome| {
        if let Some(usage) = outcome.usage.as_ref() {
            let entry = utility_usage_entry(usage, request.turn_id, provider_id, model);
            let _ = log.usage(&entry);
        }
    };

    if !prompt_caching_disabled(provider) {
        let input =
            build_summary_request_messages(Some(request.system_messages), request.messages, false);
        let estimated = estimate_messages_tokens(&input)
            + estimate_tool_definitions_tokens(&Value::Array(request.tools.to_vec()));
        if estimated + summary_max + SUMMARY_REUSE_SAFETY_TOKENS <= window {
            match send_summary_request(&client, &utility, &input, request.tools, Some("none"), true)
                .await
            {
                Ok(outcome) => {
                    record_usage(&outcome);
                    let text = js::trim_js(outcome.message.content.as_deref().unwrap_or(""));
                    let tool_calls = outcome
                        .message
                        .tool_calls
                        .as_ref()
                        .map_or(0, |calls| calls.len());
                    // 纯文本空摘要不重试：换条路径大概率还是空，等于白烧一份大输入。
                    // 但模型仍试图调工具说明复用请求不被支持，回退到 tools:[] 的专用路径。
                    if !text.is_empty() || tool_calls == 0 {
                        return Ok(extract_compaction_summary(text));
                    }
                }
                // 中止原样抛出；只有「网关不认识复用字段」才值得换路径
                Err(error) => {
                    if !is_cache_reuse_mismatch(&error) {
                        return Err(error.to_string());
                    }
                }
            }
        }
    }

    let source: Vec<Value> = messages_to_summarize
        .iter()
        .filter(|message| role(message) != Some("system"))
        .cloned()
        .collect();
    let source = fit_summary_input(&source, window, summary_max);
    let mut system = Map::new();
    system.insert("role".to_owned(), Value::String("system".to_owned()));
    system.insert(
        "content".to_owned(),
        Value::String(compaction_system_prompt()),
    );
    let mut input = vec![Value::Object(system)];
    input.extend(source);
    let outcome = send_summary_request(&client, &utility, &input, &[], None, false)
        .await
        .map_err(|error| error.to_string())?;
    record_usage(&outcome);
    Ok(extract_compaction_summary(js::trim_js(
        outcome.message.content.as_deref().unwrap_or(""),
    )))
}

// ---------------------------------------------------------------------------
// 落盘 + 重建（`commitCompaction` / `emergencyCompaction`）
// ---------------------------------------------------------------------------

fn compaction_event(payload: EventPayload) -> MeowEvent {
    MeowEvent::new(payload)
}

pub(crate) fn started_event(session_id: &str) -> MeowEvent {
    compaction_event(EventPayload::CompactionStarted(CompactionStarted {
        session_id: session_id.to_owned(),
    }))
}

fn completed_event(session_id: &str, summary: &str) -> MeowEvent {
    compaction_event(EventPayload::CompactionCompleted(CompactionCompleted {
        session_id: session_id.to_owned(),
        summary: summary.to_owned(),
    }))
}

fn failed_event(session_id: &str, message: &str) -> MeowEvent {
    compaction_event(EventPayload::CompactionFailed(CompactionFailed {
        session_id: session_id.to_owned(),
        message: message.to_owned(),
    }))
}

/// 压缩失败的统一收尾：落一条 `failed` 状态并广播事件（↔ `failCompaction`）。
fn fail_compaction(
    host: &mut dyn TurnHost,
    log: &mut SessionLog<'_>,
    session_id: &str,
    compaction_id: &str,
    message: &str,
) {
    let mut input = JsObject::new();
    input.set("compactionId", JsValue::from(compaction_id));
    input.set("status", JsValue::from("failed"));
    input.set("error", JsValue::from(message));
    let _ = log
        .store_mut()
        .append_compaction_end(&JsValue::object(input));
    let _ = log.flush();
    host.emit(failed_event(session_id, message));
    if host.hooks_enabled() {
        let _ = host.run_hook(
            "compaction_end",
            serde_json::json!({
                "hook": "compaction_end",
                "sessionId": session_id,
                "compactionId": compaction_id,
                "status": "failed",
            }),
        );
    }
}

/// `displayPath(workspace, target)`（`paths.ts:158`）：工作区内相对路径，越界绝对路径。
fn display_path(workspace: &Path, target: &str) -> String {
    meow_tool_read::paths::display_path(workspace, Path::new(target))
}

/// `COMPACTION_QUALITY_WINDOW_TURNS`（`runtime.ts:679`）：压缩后观测多少个回合。
pub const COMPACTION_QUALITY_WINDOW_TURNS: u8 = 5;

/// 压缩质量观测窗口（Node `this.compactionQuality`）：压缩前碰过的路径集合 + 之后重读命中。
#[derive(Debug, Clone, Default)]
pub struct CompactionQualityState {
    pub compaction_id: String,
    pub paths: std::collections::HashSet<String>,
    pub hits: Vec<String>,
    pub turns_left: u8,
}

/// 窗口归零时落盘的观测结果（`appendCompactionQuality`）。
#[derive(Debug, Clone, PartialEq)]
pub struct CompactionQualityReport {
    pub compaction_id: String,
    pub baseline_count: usize,
    pub reread_paths: Vec<String>,
    pub window_turns: u8,
}

impl CompactionQualityState {
    pub fn new(
        compaction_id: impl Into<String>,
        paths: impl IntoIterator<Item = String>,
        window_turns: u8,
    ) -> Self {
        Self {
            compaction_id: compaction_id.into(),
            paths: paths.into_iter().collect(),
            hits: Vec::new(),
            turns_left: window_turns,
        }
    }

    /// `noteReread(cwd, target)`：压缩后又读了压缩前碰过的文件，记一次命中。
    pub fn note_reread(&mut self, cwd: &str, target: &str) {
        if target.is_empty() {
            return;
        }
        let key = quality_path_key(Path::new(cwd), target);
        if !self.paths.contains(&key) || self.hits.iter().any(|hit| hit == &key) {
            return;
        }
        self.hits.push(key);
    }

    /// `tickCompactionQuality`：回合末推进窗口，归零时返回待落盘报告。
    pub fn tick(&mut self) -> Option<CompactionQualityReport> {
        if self.turns_left == 0 {
            return None;
        }
        self.turns_left -= 1;
        if self.turns_left > 0 {
            return None;
        }
        Some(CompactionQualityReport {
            compaction_id: self.compaction_id.clone(),
            baseline_count: self.paths.len(),
            reread_paths: self.hits.clone(),
            window_turns: COMPACTION_QUALITY_WINDOW_TURNS,
        })
    }
}

/// `qualityPathKey(cwd, target)`：相对路径（分隔符统一 `/`，Windows 忽略大小写）。
pub fn quality_path_key(cwd: &Path, target: &str) -> String {
    let resolved = meow_tool_read::paths::resolve_absolute(
        &meow_tool_read::paths::resolve_absolute(cwd).join(target),
    );
    let relative = meow_tool_read::paths::path_relative(cwd, &resolved);
    let relative = if relative.is_empty() {
        resolved.to_string_lossy().into_owned()
    } else {
        relative
    };
    let normalized = relative.replace('\\', "/");
    if cfg!(windows) {
        normalized.to_lowercase()
    } else {
        normalized
    }
}

fn truncated_line_list(text: &str, limit: usize) -> String {
    if text.encode_utf16().count() > limit {
        format!(
            "{}\n...",
            meow_workflow::text_js::truncate_utf16(text, limit)
        )
    } else {
        text.to_owned()
    }
}

/// `recentlyTouchedPaths(workspace, messages, max=20)`：压缩前读过 / 改过的文件展示路径。
fn recently_touched_paths(workspace: &Path, messages: &[Value], max: usize) -> Vec<String> {
    let mut calls: BTreeMap<&str, (&str, Value)> = BTreeMap::new();
    for message in messages {
        if role(message) != Some("assistant") {
            continue;
        }
        let Some(tool_calls) = message.get("tool_calls").and_then(Value::as_array) else {
            continue;
        };
        for call in tool_calls {
            let (Some(id), Some(function)) =
                (call.get("id").and_then(Value::as_str), call.get("function"))
            else {
                continue;
            };
            let name = string_field(function, "name").unwrap_or_default();
            let Some(arguments) = string_field(function, "arguments")
                .and_then(|text| serde_json::from_str::<Value>(text).ok())
            else {
                continue;
            };
            // Node 只收 `parsed && typeof parsed === "object" && !Array.isArray(parsed)`
            if !arguments.is_object() {
                continue;
            }
            calls.insert(id, (name, arguments));
        }
    }

    let mut paths: Vec<String> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    fn add(
        workspace: &Path,
        paths: &mut Vec<String>,
        seen: &mut std::collections::HashSet<String>,
        value: &Value,
    ) {
        let Some(target) = value.as_str().filter(|target| !target.trim().is_empty()) else {
            return;
        };
        let display = display_path(workspace, target);
        let key = if cfg!(windows) {
            display.to_lowercase()
        } else {
            display.clone()
        };
        if seen.insert(key) {
            paths.push(display);
        }
    }
    for message in messages {
        if role(message) != Some("tool") {
            continue;
        }
        let Some(id) = string_field(message, "tool_call_id") else {
            continue;
        };
        let Some((name, args)) = calls.get(id) else {
            continue;
        };
        if matches!(*name, "read_file" | "write_file" | "edit_file") {
            if let Some(path) = args.get("path") {
                add(workspace, &mut paths, &mut seen, path);
            }
        } else if *name == "read_many" {
            if let Some(items) = args.get("paths").and_then(Value::as_array) {
                for item in items {
                    add(workspace, &mut paths, &mut seen, item);
                }
            }
        } else if *name == "multi_edit" {
            for item in meow_patch::multi_edit_paths(Some(args)) {
                add(workspace, &mut paths, &mut seen, &Value::String(item));
            }
        }
        if paths.len() >= max {
            break;
        }
    }
    paths.truncate(max);
    paths
}

/// 已读/已改文件注记里的清单：能查到净改动的补 `(+added/-removed)`。
fn touched_paths_list(workspace: &Path, entries: &[JsValue], touched: &[String]) -> String {
    let mut diffs: BTreeMap<String, (f64, f64)> = BTreeMap::new();
    let values = js_entries(entries);
    let groups = meow_store::history::turn_file_change_groups(&values);
    let start = groups.len().saturating_sub(3);
    for group in &groups[start..] {
        let Some(files) = group.get("files").and_then(Value::as_array) else {
            continue;
        };
        for file in files {
            let path = string_field(file, "path").unwrap_or_default();
            let key = quality_path_key(workspace, path);
            let entry = diffs.entry(key).or_insert((0.0, 0.0));
            entry.0 += file.get("added").map(js::to_number).unwrap_or(0.0);
            entry.1 += file.get("removed").map(js::to_number).unwrap_or(0.0);
        }
    }
    let list = touched
        .iter()
        .map(|item| {
            let key = quality_path_key(workspace, item);
            match diffs.get(&key) {
                Some((added, removed)) => {
                    format!(
                        "{item} (+{}/-{})",
                        js_number_text(*added),
                        js_number_text(*removed)
                    )
                }
                None => item.clone(),
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    truncated_line_list(&list, 1_200)
}

fn js_number_text(value: f64) -> String {
    if value.is_finite() && value.fract() == 0.0 && value.abs() <= 9_007_199_254_740_992.0 {
        format!("{}", value as i64)
    } else {
        format!("{value}")
    }
}

/// `recentCommands(messages, max=12)`：最近跑过的 `run_command` 去重清单（时间顺序）。
fn recent_commands(messages: &[Value], max: usize) -> Option<String> {
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut commands: Vec<String> = Vec::new();
    for message in messages.iter().rev() {
        if commands.len() >= max {
            break;
        }
        if role(message) != Some("assistant") {
            continue;
        }
        let Some(tool_calls) = message.get("tool_calls").and_then(Value::as_array) else {
            continue;
        };
        for call in tool_calls {
            let Some(function) = call.get("function") else {
                continue;
            };
            if string_field(function, "name") != Some("run_command") {
                continue;
            }
            let Some(arguments) = string_field(function, "arguments")
                .and_then(|text| serde_json::from_str::<Value>(text).ok())
            else {
                continue;
            };
            let Some(command) = arguments
                .get("command")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|command| !command.is_empty())
            else {
                continue;
            };
            if seen.insert(command.to_owned()) {
                commands.insert(0, command.to_owned());
            }
        }
    }
    if commands.is_empty() {
        return None;
    }
    Some(truncated_line_list(&commands.join("\n"), 1_200))
}

/// 落一个压缩点并返回重建后的消息（↔ `commitCompaction`）。
pub(crate) fn commit(
    host: &mut dyn TurnHost,
    log: &mut SessionLog<'_>,
    request: &CompactionRequest<'_>,
    compaction_id: &str,
    summary: &str,
    keep_recent_messages: usize,
) -> Result<Vec<Value>, String> {
    // 压缩前的会话快照：计划快照 / 最近 3 个回合净改动都要在写摘要之前读。
    let entries_before = log.store().entries().to_vec();
    let workspace = entries_before
        .first()
        .and_then(|header| header.get("cwd"))
        .and_then(JsValue::as_string)
        .map(|cwd| std::path::PathBuf::from(cwd.to_string_lossy()));
    let touched = workspace
        .as_deref()
        .map(|workspace| recently_touched_paths(workspace, request.messages, 20))
        .unwrap_or_default();
    let touched_list = if touched.is_empty() {
        None
    } else {
        Some(touched_paths_list(
            workspace.as_deref().expect("touched 蕴含 workspace 存在"),
            &entries_before,
            &touched,
        ))
    };
    let commands = recent_commands(request.messages, 12);

    log.store_mut()
        .append_compaction_summary(summary, keep_recent_messages as f64)
        .map_err(|error| error.to_string())?;
    log.store_mut()
        .append_context_note(CONTINUE_NOTE, "plan")
        .map_err(|error| error.to_string())?;
    // 摘要之后补一份计划快照：压缩把计划相关的工具历史截掉了，避免模型丢失当前计划。
    if let Some(steps) = crate::plan_freshness::latest_plan_steps(&entries_before)
        && !steps.is_empty()
    {
        log.store_mut()
            .append_context_note(crate::plan_freshness::plan_context_note(&steps), "plan")
            .map_err(|error| error.to_string())?;
    }
    // 只注路径 + 净改动，不注内容：让模型记得这些文件已经碰过，需要细节再 read_file。
    if let Some(list) = touched_list {
        log.store_mut()
            .append_context_note(
                format!(
                    "Runtime context: files already read or changed before compaction (paths and net changes; re-read if you need contents):\n{list}"
                ),
                "plan",
            )
            .map_err(|error| error.to_string())?;
    }
    // 命令账本：路径之外再补一份「跑过什么」，压缩后模型容易把 tsc / test 再跑一遍。
    if let Some(commands) = commands {
        log.store_mut()
            .append_context_note(
                format!(
                    "Runtime context: commands already run before compaction (re-run only if you need fresh output):\n{commands}"
                ),
                "plan",
            )
            .map_err(|error| error.to_string())?;
    }
    let mut end = JsObject::new();
    end.set("compactionId", JsValue::from(compaction_id));
    end.set("status", JsValue::from("completed"));
    log.store_mut()
        .append_compaction_end(&JsValue::object(end))
        .map_err(|error| error.to_string())?;
    log.flush().map_err(|error| error.to_string())?;
    // rapid-refill 判据的时间戳（`commitCompaction` 的 `this.lastCompactionAt = Date.now()`）：
    // 只在压缩前真的碰过文件时落，与 Node 的 `touched.length` 分支一致。
    if !touched.is_empty() {
        host.note_compaction(host.now_ms());
        if let Some(workspace) = workspace.as_deref() {
            // 基线：这些文件压缩前已「交代过」；之后模型再读一遍说明摘要没兜住。
            host.set_compaction_quality(
                compaction_id,
                touched
                    .iter()
                    .map(|item| quality_path_key(workspace, item))
                    .collect(),
                COMPACTION_QUALITY_WINDOW_TURNS,
            );
        }
    }
    host.emit(completed_event(request.session_id, summary));
    if host.hooks_enabled() {
        let _ = host.run_hook(
            "compaction_end",
            serde_json::json!({
                "hook": "compaction_end",
                "sessionId": request.session_id,
                "compactionId": compaction_id,
                "status": "completed",
                "summary": summary,
            }),
        );
    }

    let entries = log.store().entries().to_vec();
    let mut rebuilt = request.system_messages.to_vec();
    rebuilt.extend(effective_messages(&entries));
    let tool_tokens = estimate_tool_definitions_tokens(&Value::Array(request.tools.to_vec()));
    let output_tokens = clamp_output_tokens(
        request.provider,
        estimate_messages_tokens(&rebuilt) + tool_tokens,
        None,
    );
    // 有声明窗口就按真实窗口裁剪；固定的 32k 上限会让 200k 模型在压缩后无故丢历史
    Ok(trim_messages(
        &rebuilt,
        context_window_or(request.provider, REBUILT_DEFAULT_WINDOW),
        Some(output_tokens),
        tool_tokens,
    ))
}

/// 零模型兜底：丢掉最旧的整单元历史，最近一段逐字保留（↔ `emergencyCompaction`）。
fn emergency(
    host: &mut dyn TurnHost,
    log: &mut SessionLog<'_>,
    request: &CompactionRequest<'_>,
    compaction_id: &str,
    recent_kept: usize,
) -> Result<Vec<Value>, String> {
    // 窗口极小时可能一条都留不下；至少保留最后一条，配对由 trimMessages 修复
    let keep = recent_kept.max(1);
    commit(
        host,
        log,
        request,
        compaction_id,
        HISTORY_DROPPED_SUMMARY,
        keep,
    )
}

/// 本地压缩连续失败达到这个次数就熔断（`runtime.ts:725`）。
pub const COMPACTION_FAILURE_LIMIT: u8 = 3;
/// 连续两次失败后的冷却时长（`runtime.ts:727` 的 `COMPACTION_COOLDOWN_MS`）。
pub const COMPACTION_COOLDOWN_MS: f64 = 600_000.0;

/// 本地压缩的健康状态（`localCompactionFailures` / `compactionCooldownUntil`）。
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct CompactionHealth {
    pub failures: u8,
    pub cooldown_until_ms: f64,
}

impl CompactionHealth {
    /// 熔断中：次数到顶，或还在冷却期内（`runtime.ts:7696-7702`）。
    pub fn circuit_broken(&self, now_ms: f64) -> bool {
        self.failures >= COMPACTION_FAILURE_LIMIT || now_ms < self.cooldown_until_ms
    }
}

/// `performCompaction`：生成摘要 → 落盘 → 返回重建后的消息。
///
/// 失败时（`allow_emergency`）退到 [`emergency`]；兜底也失败才把原错误抛给回合。
pub async fn perform(
    host: &mut dyn TurnHost,
    log: &mut SessionLog<'_>,
    request: CompactionRequest<'_>,
) -> Result<Vec<Value>, String> {
    let compaction_id = host.next_uuid();
    // 同步压缩开始前先停掉预热：两者都会改写有效历史，并行会互相踩
    // （`performCompaction` 的 `cancelWarmupCompaction()`）。
    host.warmup_cancel();
    let mut started = JsObject::new();
    started.set("compactionId", JsValue::from(compaction_id.as_str()));
    if let Some(turn_id) = request.turn_id {
        started.set("turnId", JsValue::from(turn_id));
    }
    started.set("reason", JsValue::from(request.reason));
    log.store_mut()
        .append_compaction_started(&JsValue::object(started))
        .map_err(|error| error.to_string())?;
    // `await session.flush().catch(() => undefined)`：flush 失败不改写压缩结果
    let _ = log.flush();
    host.emit(started_event(request.session_id));
    if host.hooks_enabled() {
        let _ = host.run_hook(
            "compaction_start",
            serde_json::json!({
                "hook": "compaction_start",
                "sessionId": request.session_id,
                "compactionId": compaction_id,
                "reason": request.reason,
                "messageCount": request.messages.len(),
            }),
        );
    }

    // 熔断：摘要连续失败到上限、或还在冷却期内就不再花请求，直接零模型兜底
    // （`runtime.ts:7696-7705`）。
    if request.allow_emergency && host.compaction_health().circuit_broken(host.now_ms()) {
        let health = host.compaction_health();
        eprintln!(
            "[meowcode] local compaction circuit-broken (failures={}, cooldown={}); dropping oldest history instead",
            health.failures,
            health.cooldown_until_ms > host.now_ms()
        );
        let recent = recent_kept_messages(
            log.store().entries(),
            COMPACTION_KEEP_RECENT_TOKENS,
            provider_context_window(request.provider),
        );
        return emergency(host, log, &request, &compaction_id, recent.len());
    }

    // 近期对话逐字保留：摘要只覆盖旧历史。切点按不可拆单元从最新往回消耗，
    // 与 `session.effectiveMessages` 的回放口径严格一致（`recentKeptMessages`）。
    let recent = recent_kept_messages(
        log.store().entries(),
        COMPACTION_KEEP_RECENT_TOKENS,
        provider_context_window(request.provider),
    );
    let keep = recent.len();
    // `messages.slice(0, max(0, messages.length - recent.length))`：保留段是有效历史的
    // 尾部，按条数切前缀即可（不按对象引用过滤 —— 投影会生成新对象，引用匹配不上）。
    let summarize_len = request.messages.len().saturating_sub(keep);
    let messages_to_summarize = &request.messages[..summarize_len];

    // 摘要请求优先走辅助模型（`summaryProvider = auxProvider() ?? provider`），
    // 近期保留预算仍按主 provider 的窗口算（Node `runtime.ts:7460-7473`）。
    let summary_provider = host
        .aux_provider()
        .unwrap_or_else(|| request.provider.clone());
    let outcome = match create_summary(
        host,
        log,
        &request,
        &summary_provider,
        messages_to_summarize,
    )
    .await
    {
        Ok(summary) if summary.is_empty() => Err(EMPTY_SUMMARY_ERROR.to_owned()),
        Ok(summary) => commit(host, log, &request, &compaction_id, &summary, keep),
        Err(message) => Err(message),
    };
    match outcome {
        Ok(messages) => {
            // 成功清零：`localCompactionFailures = 0; compactionFailureStreak = 0`
            host.record_compaction(true);
            Ok(messages)
        }
        Err(message) => {
            // 失败计数 + 连续两次失败进入 10 分钟冷却（`runtime.ts:7767-7772`）。
            if request.allow_emergency {
                host.record_compaction(false);
            }
            // 中止是用户行为，不是压缩失败；这里没有 abort 通道，一律按失败处理。
            if !request.allow_emergency {
                fail_compaction(host, log, request.session_id, &compaction_id, &message);
                return Err(message);
            }
            match emergency(host, log, &request, &compaction_id, keep) {
                Ok(messages) => Ok(messages),
                Err(fallback) => {
                    fail_compaction(host, log, request.session_id, &compaction_id, &message);
                    Err(format!(
                        "{message} (emergency compaction failed: {fallback})"
                    ))
                }
            }
        }
    }
}

/// 一轮请求被放弃时的用量撤回事件（↔ `retractPendingUsage`）。
///
/// `stream()` 一进来就会先撤回上一轮没等到 `recordUsage` 的样本：溢出失败的那一轮
/// 没有 usage，重发前必须把它标掉，否则前端会留一条永远不结算的用量。
pub fn retracted_usage_event(session_id: &str, round_id: &str) -> MeowEvent {
    let usage = meow_events::Usage {
        session_id: session_id.to_owned(),
        round_id: round_id.to_owned(),
        r#final: None,
        retracted: Some(true),
        source: None,
        model: None,
        input_tokens: None,
        uncached_input_tokens: None,
        output_tokens: None,
        cache_read_tokens: None,
        cache_write_tokens: None,
        cache_state: None,
        cache_reason: None,
    };
    compaction_event(EventPayload::Usage(usage))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(status: u16, body: &str) -> NetError {
        NetError::Request {
            status,
            body: body.to_owned(),
        }
    }

    #[test]
    fn overflow_is_status_413_or_a_known_phrase() {
        assert!(is_context_overflow(&request(413, "{}")));
        assert!(is_context_overflow(&request(
            400,
            r#"{"error":{"message":"prompt is too long: 41234 tokens > 32768 maximum"}}"#
        )));
        assert!(is_context_overflow(&request(
            400,
            "This model's maximum context length is 8192 tokens"
        )));
        assert!(is_context_overflow(&NetError::Transport(
            "requested input length 9000 exceeds maximum input length 8000".to_owned()
        )));
    }

    #[test]
    fn overflow_ignores_configuration_and_rate_limit_phrases() {
        // 参数配错 / 限流：压缩输入救不了，不能当成上下文溢出
        assert!(!is_context_overflow(&request(
            400,
            "rate limit reached for requests"
        )));
        assert!(!is_context_overflow(&request(
            400,
            "max_tokens must be less than or equal to 4096"
        )));
        assert!(!is_context_overflow(&request(
            400,
            "invalid max_tokens value"
        )));
        assert!(!is_context_overflow(&request(500, "internal error")));
    }

    #[test]
    fn overflow_floor_is_twenty_percent_clamped_to_4k_32k() {
        assert_eq!(overflow_floor(200_000.0), 32_768.0);
        assert_eq!(overflow_floor(8_192.0), 4_096.0);
        assert_eq!(overflow_floor(40_000.0), 8_000.0);
    }

    fn entry(text: &str) -> JsValue {
        JsValue::parse(text).expect("测试条目不是合法 JSON")
    }

    fn message(text: &str) -> JsValue {
        entry(&format!(
            r#"{{"type":"message","message":{{"role":"assistant","content":"{text}"}}}}"#
        ))
    }

    #[test]
    fn effective_messages_replays_summary_then_kept_segment_then_notes() {
        let entries = vec![
            message("first"),
            message("second"),
            entry(r#"{"type":"compaction_summary","summary":"HANDOFF","keepRecentMessages":1}"#),
            message("third"),
            entry(r#"{"type":"context_note","source":"plan","content":"NOTE"}"#),
        ];
        let messages = effective_messages(&entries);
        assert_eq!(messages.len(), 4);
        assert_eq!(
            messages[0]["content"],
            Value::String("Earlier conversation summary:\nHANDOFF".to_owned())
        );
        assert_eq!(messages[1]["content"], Value::String("second".to_owned()));
        assert_eq!(messages[2]["content"], Value::String("third".to_owned()));
        assert_eq!(messages[3]["content"], Value::String("NOTE".to_owned()));
    }

    #[test]
    fn recent_kept_messages_returns_empty_when_everything_fits() {
        let entries = vec![message("only")];
        assert!(recent_kept_messages(&entries, COMPACTION_KEEP_RECENT_TOKENS, None).is_empty());
        // 预算按窗口 20% 收缩（下限 2000），但单条消息永远算「整个有效历史」
        assert!(
            recent_kept_messages(&entries, COMPACTION_KEEP_RECENT_TOKENS, Some(8_192.0)).is_empty()
        );
    }

    #[test]
    fn compaction_note_helpers_collect_paths_diffs_and_commands() {
        let workspace = std::env::temp_dir().join(format!(
            "meow-compaction-notes-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| elapsed.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&workspace).unwrap();
        let messages: Vec<Value> = serde_json::from_str(
            r#"[
              {"role":"assistant","tool_calls":[
                {"id":"c1","function":{"name":"read_file","arguments":"{\"path\":\"a.ts\"}"}},
                {"id":"c2","function":{"name":"run_command","arguments":"{\"command\":\"  cargo test  \"}"}}
              ]},
              {"role":"tool","tool_call_id":"c1","content":"ok"},
              {"role":"assistant","tool_calls":[
                {"id":"c3","function":{"name":"run_command","arguments":"{\"command\":\"cargo test\"}"}},
                {"id":"c4","function":{"name":"run_command","arguments":"{\"command\":\"cargo check\"}"}}
              ]},
              {"role":"tool","tool_call_id":"c3","content":"ok"}
            ]"#,
        )
        .unwrap();
        // 只读/写列表按工具消息顺序去重；命令按时间顺序（最后一个回合的调用在前）
        assert_eq!(
            recently_touched_paths(&workspace, &messages, 20),
            vec!["a.ts"]
        );
        assert_eq!(
            recent_commands(&messages, 12).as_deref(),
            Some("cargo check\ncargo test")
        );

        // 净改动只统计最近 3 个已完成回合；同一文件累加
        let entries = vec![
            entry(r#"{"type":"turn_start","turnId":"t1"}"#),
            entry(r#"{"type":"file_change","path":"old.ts","diff":"+ a"}"#),
            entry(r#"{"type":"turn_end","turnId":"t1","status":"completed"}"#),
            entry(r#"{"type":"turn_start","turnId":"t2"}"#),
            entry(r#"{"type":"file_change","path":"a.ts","diff":"+ a\n+ b\n- x"}"#),
            entry(r#"{"type":"turn_end","turnId":"t2","status":"completed"}"#),
            entry(r#"{"type":"turn_start","turnId":"t3"}"#),
            entry(r#"{"type":"file_change","path":"a.ts","diff":"+ c"}"#),
            entry(r#"{"type":"turn_end","turnId":"t3","status":"completed"}"#),
            entry(r#"{"type":"turn_start","turnId":"t4"}"#),
            entry(r#"{"type":"file_change","path":"a.ts","diff":"- y"}"#),
            entry(r#"{"type":"turn_end","turnId":"t4","status":"completed"}"#),
        ];
        assert_eq!(
            touched_paths_list(
                &workspace,
                &entries,
                &["a.ts".to_owned(), "old.ts".to_owned()]
            ),
            "a.ts (+3/-2)\nold.ts"
        );
        std::fs::remove_dir_all(&workspace).ok();
    }

    struct NoteHost {
        noted: Vec<f64>,
    }

    impl TurnHost for NoteHost {
        fn emit(&mut self, _event: MeowEvent) {}
        fn now_ms(&self) -> f64 {
            42.0
        }
        fn now_iso(&mut self) -> String {
            "2026-01-01T00:00:00.000Z".to_owned()
        }
        fn next_uuid(&mut self) -> String {
            "00000000-0000-4000-8000-000000000000".to_owned()
        }
        fn client(&self) -> meow_providers::net::Client {
            unreachable!("commit 不发起请求")
        }
        fn note_compaction(&mut self, now_ms: f64) {
            self.noted.push(now_ms);
        }
    }

    #[test]
    fn commit_writes_plan_touched_and_command_notes_before_compaction_end() {
        let root = std::env::temp_dir().join(format!(
            "meow-compaction-commit-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| elapsed.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&root).unwrap();
        let workspace = root.join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let mut store = meow_session::SessionStore::create(
            root.join("s.jsonl"),
            &workspace.to_string_lossy(),
            &meow_session::CreateOptions::default(),
        )
        .unwrap();
        store
            .append_plan(
                &JsValue::parse(r#"[{"title":"Step one","status":"in_progress"}]"#).unwrap(),
                None,
            )
            .unwrap();
        store
            .append_turn_start(&JsValue::parse(r#"{"turnId":"t1"}"#).unwrap())
            .unwrap();
        store
            .append_file_change("a.ts", "edit_file", "+ x\n- y")
            .unwrap();
        store
            .append_turn_end(&JsValue::parse(r#"{"turnId":"t1","status":"completed"}"#).unwrap())
            .unwrap();
        let messages: Vec<Value> = serde_json::from_str(
            r#"[
              {"role":"assistant","tool_calls":[
                {"id":"c1","function":{"name":"write_file","arguments":"{\"path\":\"a.ts\"}"}},
                {"id":"c2","function":{"name":"run_command","arguments":"{\"command\":\"cargo test\"}"}}
              ]},
              {"role":"tool","tool_call_id":"c1","content":"ok"},
              {"role":"tool","tool_call_id":"c2","content":"ok"}
            ]"#,
        )
        .unwrap();
        let system_messages: Vec<Value> = Vec::new();
        let tools: Vec<Value> = Vec::new();
        let provider = serde_json::json!({ "contextWindow": 32_000 });
        let request = CompactionRequest {
            session_id: "s1",
            turn_id: None,
            provider: &provider,
            tools: &tools,
            system_messages: &system_messages,
            messages: &messages,
            reason: "manual",
            allow_emergency: false,
        };
        let mut host = NoteHost { noted: Vec::new() };
        let mut log = SessionLog::new(&mut store);
        commit(&mut host, &mut log, &request, "c1", "SUMMARY", 0).unwrap();
        let notes: Vec<(String, String)> = log
            .store()
            .entries()
            .iter()
            .filter(|entry| {
                entry
                    .get("type")
                    .and_then(JsValue::as_string)
                    .is_some_and(|kind| kind.to_string_lossy() == "context_note")
            })
            .map(|entry| {
                (
                    entry
                        .get("source")
                        .and_then(JsValue::as_string)
                        .map(|value| value.to_string_lossy())
                        .unwrap_or_default(),
                    entry
                        .get("content")
                        .and_then(JsValue::as_string)
                        .map(|value| value.to_string_lossy())
                        .unwrap_or_default(),
                )
            })
            .collect();
        assert_eq!(notes.len(), 4, "{notes:?}");
        assert_eq!(notes[0].1, CONTINUE_NOTE);
        assert!(
            notes[1]
                .1
                .starts_with("Runtime context: current task plan (latest snapshot; supersedes earlier plans):\n1. [in_progress] Step one"),
            "{:?}",
            notes[1]
        );
        assert!(notes[2].1.ends_with("a.ts (+1/-1)"), "{:?}", notes[2]);
        assert!(notes[3].1.ends_with("cargo test"), "{:?}", notes[3]);
        assert!(
            notes.iter().all(|(source, _)| source == "plan"),
            "{notes:?}"
        );
        assert_eq!(host.noted, vec![42.0]);
        std::fs::remove_dir_all(&root).ok();
    }
}

// ---------------------------------------------------------------------------
// 后台预热摘要（`WarmupCompaction` / `applyWarmupSummary`）
// ---------------------------------------------------------------------------

/// 后台预生成好的压缩摘要（↔ `WarmupCompaction`）。
///
/// 槽位为空就是「没有可采用的预热」（未启动 / 仍在生成 / 已失败 / 已被消费），溢出路径
/// 照旧逐档降级。摘要在后台生成时就已冻结，采用它只剩落盘与重建的毫秒级开销。
#[derive(Debug, Clone, PartialEq)]
pub struct WarmupCompaction {
    /// 生成时所属的会话（Node 用对象身份比对，这里用 id）。
    pub session_id: String,
    /// 摘要覆盖的有效历史前缀长度：抓取时 `effectiveMessages.length - 保留段长度`。
    pub prefix_length: usize,
    pub summary: String,
}

/// 采用预热摘要的结果：与全量压缩同属 stage 3，区别只是不花模型调用。
#[derive(Debug, Clone, PartialEq)]
pub struct WarmupAdoption {
    pub messages: Vec<Value>,
    pub stage: u8,
    /// 落盘 `appendCompactionSummary` 时的保留条数（`effectiveMessages.length - prefixLength`）。
    pub keep_recent_messages: usize,
}

/// 第 0 档：采用一份已就绪的预热摘要（↔ `escalateOnOverflow` 的 stage 0 + `applyWarmupSummary`）。
///
/// 摘要覆盖抓取时的前缀 `[0, prefix_length)`，此后新增的条目全部逐字保留；保留条数按
/// `effectiveMessages.length - prefixLength` 算，再由 [`effective_messages`] 从压缩点往回切，
/// 与 `commitCompaction` 同一口径。重建结果（摘要条目 → 保留段 → 衔接语 → 按窗口裁剪）与
/// [`perform`] 一致，但这里不写会话：调用方必须先落盘 `compaction_summary`
/// （[`WarmupAdoption::keep_recent_messages`]）与衔接语，否则下一次
/// `effective_messages` 读不到这个压缩点，重发的历史会又变回压缩前。
pub fn adopt_ready_warmup(
    warmup: Option<&WarmupCompaction>,
    request: &CompactionRequest<'_>,
    entries: &[JsValue],
) -> Option<WarmupAdoption> {
    let warmup = warmup.filter(|warmup| warmup.session_id == request.session_id)?;
    // ready 态必然带非空摘要（空摘要按失败处理），空值只可能是槽位被构造错了
    if warmup.summary.is_empty() {
        return None;
    }
    let keep_recent_messages = effective_messages(entries)
        .len()
        .saturating_sub(warmup.prefix_length);
    let mut with_summary = entries.to_vec();
    with_summary.push(summary_entry(
        entries,
        &warmup.summary,
        keep_recent_messages,
    ));
    with_summary.push(context_note_entry(CONTINUE_NOTE));
    let mut rebuilt = request.system_messages.to_vec();
    rebuilt.extend(effective_messages(&with_summary));
    let messages = fit_rebuilt(rebuilt, request.provider, request.tools);
    Some(WarmupAdoption {
        messages,
        stage: 3,
        keep_recent_messages,
    })
}

/// 压缩后写进会话的衔接语（`commit` 落盘的那一条）：采用预热摘要的落盘点必须写同一句。
pub fn continue_note() -> &'static str {
    CONTINUE_NOTE
}

/// `appendCompactionSummary` 会落盘的条目：只建 `effective_messages` 读得到的那几个键。
fn summary_entry(entries: &[JsValue], summary: &str, keep: usize) -> JsValue {
    let mut object = JsObject::new();
    object.set("type", JsValue::from("compaction_summary"));
    object.set("summary", JsValue::from(summary));
    if keep > 0 {
        object.set("keepRecentMessages", JsValue::number(keep as f64));
        let boundary = thinking_boundary(entries, keep);
        if boundary > 0 {
            object.set("thinkingKeepFromRetained", JsValue::number(boundary as f64));
        }
    }
    JsValue::Object(object)
}

/// 保留段里 thinking 的切点（`appendCompactionSummary` 的 `thinkingKeepFromRetained`）。
fn thinking_boundary(entries: &[JsValue], keep: usize) -> usize {
    let messages: Vec<Value> = js_entries(entries)
        .iter()
        .filter(|entry| entry_type(entry) == Some("message"))
        .filter_map(|entry| entry.get("message").cloned())
        .collect();
    let start = messages.len().saturating_sub(keep);
    meow_context::retained_thinking_boundary(&messages[start..])
}

/// `appendContextNote(CONTINUE_NOTE)` 的同形条目。
fn context_note_entry(content: &str) -> JsValue {
    let mut object = JsObject::new();
    object.set("type", JsValue::from("context_note"));
    object.set("source", JsValue::from("plan"));
    object.set("content", JsValue::from(content));
    JsValue::Object(object)
}

/// `commit` 的重建收尾：有声明窗口就按真实窗口裁剪，固定 32k 会让大窗口模型无故丢历史。
fn fit_rebuilt(rebuilt: Vec<Value>, provider: &Value, tools: &[Value]) -> Vec<Value> {
    let tool_tokens = estimate_tool_definitions_tokens(&Value::Array(tools.to_vec()));
    let output_tokens = clamp_output_tokens(
        provider,
        estimate_messages_tokens(&rebuilt) + tool_tokens,
        None,
    );
    trim_messages(
        &rebuilt,
        context_window_or(provider, REBUILT_DEFAULT_WINDOW),
        Some(output_tokens),
        tool_tokens,
    )
}

// ---------------------------------------------------------------------------
// 后台预热的生成端（`maybeStartCompactionWarmup` / `cancelWarmupCompaction`）
// ---------------------------------------------------------------------------

/// 预热触发的软阈值比例（↔ `COMPACTION_WARMUP_RATIO`）。
pub const COMPACTION_WARMUP_RATIO: f64 = 0.8;
/// 总量硬闸（↔ `COMPACTION_WARMUP_MAX_RATIO`）：按窗口比值算，不随预留口径移动。
pub const COMPACTION_WARMUP_MAX_RATIO: f64 = 0.95;
/// 连续失败上限（↔ `warmupFailures >= 2`）：达到后不再预热，冷却结束只放行一次探测。
pub const COMPACTION_WARMUP_FAILURE_LIMIT: u8 = 2;
/// rapid-refill 抖动窗口（↔ `RAPID_REFILL_WINDOW_MS`）：刚压完 3 分钟内又冲回阈值。
pub const RAPID_REFILL_WINDOW_MS: f64 = 180_000.0;
/// rapid-refill 熔断计数（↔ `RAPID_REFILL_LIMIT`）：连续 2 次进冷却。
pub const RAPID_REFILL_LIMIT: u32 = 2;
/// rapid-refill 时挂到历史尾部的可操作提醒（↔ 调用点的 `appendContextNote`）。
pub const RAPID_REFILL_NOTE: &str = "Runtime context: the context was just compacted but is filling up again because large files are being re-read or long commands re-run. Read with offset/limit, cite the earlier summary instead of re-reading whole files, and do not re-run commands already recorded above.";

/// 预热槽位的状态（↔ `WarmupCompaction.state`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WarmupPhase {
    Running,
    Ready,
    Failed,
}

/// 一次后台预热（↔ `WarmupCompaction`）：槽位为空 = 没有可采用的预热。
#[derive(Debug, Clone, PartialEq)]
pub struct WarmupSlot {
    pub session_id: String,
    pub provider_id: String,
    pub model: String,
    /// 摘要覆盖的有效历史前缀长度（抓取时 `effectiveMessages.length - 保留段长度`）。
    pub prefix_length: usize,
    /// 抓取时捕获的投影对话（Node 用它提取读写过哪些文件，这里保留同形快照）。
    pub messages: Vec<Value>,
    pub phase: WarmupPhase,
    pub summary: String,
}

/// 预热闸门的输入（`maybeStartCompactionWarmup` 的判定材料）。
#[derive(Debug, Clone, PartialEq)]
pub struct WarmupGateInput {
    /// `provider.contextWindow` 为真值（`undefined` / `null` / `0` 都算没有窗口）。
    pub has_context_window: bool,
    /// `getContextUsage().usedTokens`。
    pub used_tokens: f64,
    /// `getContextUsage().contextWindow`（判定用的窗口，不是 `provider.contextWindow`）。
    pub usage_window: f64,
    /// `getContextUsage().source === "usage"`。
    pub usage_from_real: bool,
    /// `compactionTriggerTokens(window, provider.maxTokens, ratio)`。
    pub trigger_tokens: f64,
    /// `session.recentKeptMessages(...)` 的条数。
    pub recent_len: usize,
    /// `effectiveMessages.length - recent.length`。
    pub prefix_length: usize,
}

/// 闸门拒绝的原因（→ `maybeStartCompactionWarmup` 的提前 return）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WarmupSkip {
    /// 宿主没有预热能力（Rust 独有的缺省实现）。
    Unsupported,
    NoContextWindow,
    SlotBusy,
    Cooldown,
    UsageUnavailable,
    BelowThreshold,
    AboveMaxRatio,
    NoSummarizableHistory,
}

/// 一次闸门判定的结论。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WarmupDecision {
    Start,
    /// rapid-refill：挂提醒并计数，不启动预热（↔ 调用点的 `appendContextNote`）。
    RapidRefill,
    Skip(WarmupSkip),
}

/// 后台预热的状态机（`warmupCompaction` / `warmupFailures` / `compactionCooldownUntil` /
/// `lastCompactionAt` / `rapidRefills`），挂在宿主上跨回合累计。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct WarmupState {
    pub failures: u8,
    pub cooldown_until_ms: f64,
    pub last_compaction_at: f64,
    pub rapid_refills: u32,
    pub slot: Option<WarmupSlot>,
}

impl WarmupState {
    /// 闸门判定（`maybeStartCompactionWarmup` 的前半段），按 Node 的顺序逐条短路。
    ///
    /// `now_ms` 是按需取的时钟：Node 只在失败冷却与 rapid-refill 判定里调 `Date.now()`，
    /// 脚本化时钟的回合契约依赖它「没到分支就不取」。
    ///
    /// 会就地推进两处状态：冷却结束后的 `warmupFailures = 1` 探测位与 rapid-refill 计数。
    pub fn evaluate(
        &mut self,
        input: &WarmupGateInput,
        now_ms: &mut dyn FnMut() -> f64,
    ) -> WarmupDecision {
        if !input.has_context_window {
            return WarmupDecision::Skip(WarmupSkip::NoContextWindow);
        }
        if self.slot.is_some() {
            return WarmupDecision::Skip(WarmupSkip::SlotBusy);
        }
        if self.failures >= COMPACTION_WARMUP_FAILURE_LIMIT {
            // 冷却期内不再预热；冷却结束放行一次探测，失败会重新进冷却。
            if now_ms() < self.cooldown_until_ms {
                return WarmupDecision::Skip(WarmupSkip::Cooldown);
            }
            self.failures = 1;
        }
        if !input.usage_from_real || input.usage_window.is_nan() || input.usage_window <= 0.0 {
            return WarmupDecision::Skip(WarmupSkip::UsageUnavailable);
        }
        // 软阈值带绝对预留；95% 总量硬闸单独按窗口比值判，不随预留口径移动。
        if input.trigger_tokens <= 0.0 || input.used_tokens < input.trigger_tokens {
            return WarmupDecision::Skip(WarmupSkip::BelowThreshold);
        }
        // rapid-refill 熔断：刚压完又冲回阈值，先挂提醒并计数，连续 2 次进冷却。
        if self.last_compaction_at > 0.0
            && now_ms() - self.last_compaction_at < RAPID_REFILL_WINDOW_MS
        {
            self.rapid_refills += 1;
            if self.rapid_refills >= RAPID_REFILL_LIMIT {
                self.cooldown_until_ms = now_ms() + COMPACTION_COOLDOWN_MS;
                self.rapid_refills = 0;
            }
            return WarmupDecision::RapidRefill;
        }
        self.rapid_refills = 0;
        if input.used_tokens / input.usage_window >= COMPACTION_WARMUP_MAX_RATIO {
            return WarmupDecision::Skip(WarmupSkip::AboveMaxRatio);
        }
        // 没有可摘要的旧历史（全部都在逐字保留预算内）就不预热。
        if input.recent_len == 0 || input.prefix_length == 0 {
            return WarmupDecision::Skip(WarmupSkip::NoSummarizableHistory);
        }
        WarmupDecision::Start
    }

    /// 槽位置为 running（`this.warmupCompaction = warmup`）。
    pub fn begin(&mut self, slot: WarmupSlot) {
        self.slot = Some(slot);
    }

    /// 摘要生成成功：槽位 ready，失败计数与冷却清零（`warmupFailures = 0`）。
    pub fn mark_ready(&mut self, summary: String) {
        if let Some(slot) = self.slot.as_mut() {
            slot.summary = summary;
            slot.phase = WarmupPhase::Ready;
        }
        self.failures = 0;
        self.cooldown_until_ms = 0.0;
    }

    /// 摘要生成失败：槽位 failed，失败计数 + 1，连续两次失败进 10 分钟冷却
    /// （`Date.now()` 也只在进冷却这一支取）。
    pub fn mark_failed(&mut self, now_ms: &mut dyn FnMut() -> f64) {
        if let Some(slot) = self.slot.as_mut() {
            slot.phase = WarmupPhase::Failed;
        }
        self.failures = self.failures.saturating_add(1);
        if self.failures >= COMPACTION_WARMUP_FAILURE_LIMIT {
            self.cooldown_until_ms = now_ms() + COMPACTION_COOLDOWN_MS;
        }
    }

    /// 取消并丢弃后台预热（`cancelWarmupCompaction`）。
    pub fn cancel(&mut self) {
        self.slot = None;
    }

    /// 一次性取走已就绪的预热（`takeReadyWarmup`）：不是当前会话或还没就绪时返回 `None`。
    pub fn take_ready(&mut self, session_id: &str) -> Option<WarmupCompaction> {
        let ready = self
            .slot
            .as_ref()
            .is_some_and(|slot| slot.session_id == session_id && slot.phase == WarmupPhase::Ready);
        if !ready {
            return None;
        }
        let slot = self.slot.take().expect("ready 蕴含槽位存在");
        Some(WarmupCompaction {
            session_id: slot.session_id,
            prefix_length: slot.prefix_length,
            summary: slot.summary,
        })
    }

    /// `commitCompaction` 的 `this.lastCompactionAt = Date.now()`（rapid-refill 的基准）。
    pub fn note_compaction(&mut self, now_ms: f64) {
        self.last_compaction_at = now_ms;
    }
}

/// 一次预热尝试的输入（`maybeStartCompactionWarmup(session, provider, ratio)` 的材料）。
pub struct WarmupAttempt<'a> {
    pub session_id: &'a str,
    /// 回合主 provider（阈值、窗口、保留预算都按它算）
    pub provider: &'a Value,
    /// `this.auxProvider()`：预热摘要走辅助 provider，未配置时回退主 provider。
    pub aux_provider: Option<Value>,
    pub tools: &'a [Value],
    pub system_messages: &'a [Value],
    pub turn_id: Option<&'a str>,
    /// `this.usageAnchor`：`getContextUsage()` 的真实用量锚点。
    pub anchor: Option<ContextUsageAnchor>,
    pub ratio: f64,
}

/// 一次预热尝试的结果。
#[derive(Debug, Clone, PartialEq)]
pub enum WarmupOutcome {
    Skipped(WarmupSkip),
    RapidRefill,
    Completed,
    Failed(String),
    /// 回合中止 / 请求被取消：不落事件、不计数（Node 的 `controller.signal.aborted` 分支）。
    Aborted,
}

fn warmup_event(session_id: &str, phase: CompactionWarmupPhase, error: Option<&str>) -> MeowEvent {
    compaction_event(EventPayload::CompactionWarmup(CompactionWarmup {
        session_id: session_id.to_owned(),
        phase,
        error: error.map(str::to_owned),
    }))
}

/// 达到占用阈值就启动后台预热压缩（↔ `maybeStartCompactionWarmup`）。
///
/// 摘要请求走既有辅助通道（`create_summary` 的复用前缀 + 专用降级梯），生成结果留在宿主的
/// 预热槽位里，等溢出 / 主动压缩时一次性消费。Rust 的回合是串行 await 的，所以这里不另起
/// 后台任务：摘要与事件在「用量结算之后、下一轮请求之前」同步完成，槽位的可见性、
/// 失败计数与取消语义与 Node 一致。
pub async fn maybe_start_warmup(
    host: &mut dyn TurnHost,
    log: &mut SessionLog<'_>,
    attempt: &WarmupAttempt<'_>,
) -> WarmupOutcome {
    let entries = log.store().entries().to_vec();
    let effective = effective_messages(&entries);
    let window = provider_context_window(attempt.provider);
    let recent = recent_kept_messages(&entries, COMPACTION_KEEP_RECENT_TOKENS, window);
    let prefix_length = effective.len().saturating_sub(recent.len());
    let anchored = estimate_context_tokens(&effective, attempt.anchor.as_ref());
    let usage_window = window.unwrap_or(0.0);
    let trigger_tokens = compaction_trigger_tokens(
        usage_window,
        attempt.provider.get("maxTokens").map(js::to_number),
        Some(attempt.ratio),
    );
    let decision = host.warmup_gate(&WarmupGateInput {
        has_context_window: window.is_some(),
        used_tokens: anchored.tokens,
        usage_window,
        usage_from_real: anchored.source == UsageSource::Usage,
        trigger_tokens,
        recent_len: recent.len(),
        prefix_length,
    });
    match decision {
        WarmupDecision::Skip(reason) => return WarmupOutcome::Skipped(reason),
        WarmupDecision::RapidRefill => {
            // `void session.appendContextNote(...).catch(() => undefined)`：挂一条可操作提醒。
            let _ = log
                .store_mut()
                .append_context_note(RAPID_REFILL_NOTE, "plan");
            let _ = log.flush();
            return WarmupOutcome::RapidRefill;
        }
        WarmupDecision::Start => {}
    }

    // 辅助模型：预热摘要走辅助 provider（采用摘要只取文本，takeReadyWarmup 不校验 provider）。
    let summary_provider = attempt
        .aux_provider
        .clone()
        .unwrap_or_else(|| attempt.provider.clone());
    let protocol = summary_provider
        .get("protocol")
        .and_then(Value::as_str)
        .unwrap_or("openai-chat-completions");
    let prefix = &effective[..prefix_length];
    // 复用路径发与主请求逐字节一致的全量对话（主路径带滞回投影，这里同口径）；回退路径只发
    // 投影后的旧前缀。
    let mut full_messages = attempt.system_messages.to_vec();
    full_messages.extend(meow_context::project_for_main_path(&effective));
    let mut summary_messages = attempt.system_messages.to_vec();
    summary_messages.extend(meow_context::project_for_request(
        prefix,
        protocol,
        meow_context::ProjectionOptions::default(),
    ));

    host.warmup_begin(WarmupSlot {
        session_id: attempt.session_id.to_owned(),
        provider_id: string_field(&summary_provider, "id")
            .unwrap_or_default()
            .to_owned(),
        model: string_field(&summary_provider, "model")
            .unwrap_or_default()
            .to_owned(),
        prefix_length,
        messages: full_messages.clone(),
        phase: WarmupPhase::Running,
        summary: String::new(),
    });
    host.emit(warmup_event(
        attempt.session_id,
        CompactionWarmupPhase::Started,
        None,
    ));

    let request = CompactionRequest {
        session_id: attempt.session_id,
        turn_id: attempt.turn_id,
        provider: &summary_provider,
        tools: attempt.tools,
        system_messages: attempt.system_messages,
        messages: &full_messages,
        reason: "warmup",
        allow_emergency: false,
    };
    let outcome = create_summary(host, log, &request, &summary_provider, &summary_messages).await;
    // `if (controller.signal.aborted || isAbortError(error)) return;`：中止不落事件、不计数。
    if host.aborted() {
        host.warmup_cancel();
        return WarmupOutcome::Aborted;
    }
    match outcome {
        Ok(summary) if summary.is_empty() => {
            host.warmup_failed();
            host.emit(warmup_event(
                attempt.session_id,
                CompactionWarmupPhase::Failed,
                Some(EMPTY_SUMMARY_ERROR),
            ));
            WarmupOutcome::Failed(EMPTY_SUMMARY_ERROR.to_owned())
        }
        Ok(summary) => {
            host.warmup_ready(summary);
            host.emit(warmup_event(
                attempt.session_id,
                CompactionWarmupPhase::Completed,
                None,
            ));
            WarmupOutcome::Completed
        }
        Err(message) => {
            // `NetError::Aborted` 的文案就是 "Aborted"：与 Node 的 `isAbortError` 同义。
            if message == "Aborted" {
                host.warmup_cancel();
                return WarmupOutcome::Aborted;
            }
            host.warmup_failed();
            host.emit(warmup_event(
                attempt.session_id,
                CompactionWarmupPhase::Failed,
                Some(&message),
            ));
            WarmupOutcome::Failed(message)
        }
    }
}

#[cfg(test)]
mod warmup_tests {
    use super::*;

    fn entry(text: &str) -> JsValue {
        JsValue::parse(text).expect("测试条目不是合法 JSON")
    }

    fn conversation() -> Vec<JsValue> {
        vec![
            entry(r#"{"type":"message","message":{"role":"user","content":"first"}}"#),
            entry(r#"{"type":"message","message":{"role":"assistant","content":"second"}}"#),
            entry(r#"{"type":"message","message":{"role":"user","content":"third"}}"#),
        ]
    }

    fn provider() -> Value {
        serde_json::json!({ "contextWindow": 32_000 })
    }

    fn adopt<'a>(
        warmup: Option<&WarmupCompaction>,
        provider: &'a Value,
        system_messages: &'a [Value],
        tools: &'a [Value],
        entries: &[JsValue],
    ) -> Option<WarmupAdoption> {
        adopt_ready_warmup(
            warmup,
            &CompactionRequest {
                session_id: "session-1",
                turn_id: None,
                provider,
                tools,
                system_messages,
                messages: &[],
                reason: "overflow",
                allow_emergency: true,
            },
            entries,
        )
    }

    #[test]
    fn ready_warmup_is_adopted_as_stage_three_with_summary_and_kept_tail() {
        let entries = conversation();
        let provider = provider();
        let warmup = WarmupCompaction {
            session_id: "session-1".to_owned(),
            // 摘要覆盖前两条，抓取之后落盘的第三条逐字保留
            prefix_length: 2,
            summary: "HANDOFF".to_owned(),
        };
        let adoption = adopt(Some(&warmup), &provider, &[], &[], &entries).expect("应该采用预热");
        assert_eq!(adoption.stage, 3);
        assert_eq!(adoption.keep_recent_messages, 1);
        assert_eq!(
            adoption.messages[0]["content"],
            Value::String("Earlier conversation summary:\nHANDOFF".to_owned())
        );
        // 抓取之后落盘的第三条逐字保留在摘要与衔接语之间
        assert_eq!(
            adoption.messages[1]["content"],
            Value::String("third".to_owned())
        );
        assert_eq!(
            adoption.messages[2]["content"],
            Value::String(CONTINUE_NOTE.to_owned())
        );
        assert_eq!(adoption.messages.len(), 3);
    }

    #[test]
    fn warmup_covering_the_whole_history_keeps_nothing_verbatim() {
        let entries = conversation();
        let provider = provider();
        let warmup = WarmupCompaction {
            session_id: "session-1".to_owned(),
            prefix_length: entries.len(),
            summary: "HANDOFF".to_owned(),
        };
        let adoption = adopt(Some(&warmup), &provider, &[], &[], &entries).expect("应该采用预热");
        assert_eq!(adoption.keep_recent_messages, 0);
        assert_eq!(adoption.messages.len(), 2);
        assert_eq!(
            adoption.messages[1]["content"],
            Value::String(CONTINUE_NOTE.to_owned())
        );
    }

    #[test]
    fn without_a_ready_warmup_the_overflow_path_is_unchanged() {
        let entries = conversation();
        let provider = provider();
        assert!(adopt(None, &provider, &[], &[], &entries).is_none());
        // 别的会话的预热不能跨会话采用（Node 比的是 SessionStore 身份）
        let other = WarmupCompaction {
            session_id: "session-2".to_owned(),
            prefix_length: 2,
            summary: "HANDOFF".to_owned(),
        };
        assert!(adopt(Some(&other), &provider, &[], &[], &entries).is_none());
        // ready 态的空摘要按失败处理，采用它等于白丢历史
        let empty = WarmupCompaction {
            session_id: "session-1".to_owned(),
            prefix_length: 2,
            summary: String::new(),
        };
        assert!(adopt(Some(&empty), &provider, &[], &[], &entries).is_none());
    }

    #[test]
    fn compaction_quality_tracks_rereads_and_emits_after_the_window() {
        let workspace = if cfg!(windows) { "C:/work" } else { "/work" };
        let mut quality = CompactionQualityState::new(
            "compaction-1",
            vec![quality_path_key(Path::new(workspace), "src/a.ts")],
            2,
        );
        quality.note_reread(workspace, "src/a.ts");
        quality.note_reread(workspace, "./src/a.ts");
        quality.note_reread(workspace, "src/other.ts");
        assert_eq!(quality.hits, vec!["src/a.ts".to_owned()]);
        assert!(quality.tick().is_none());
        let report = quality.tick().expect("窗口归零后应产出报告");
        assert_eq!(report.compaction_id, "compaction-1");
        assert_eq!(report.baseline_count, 1);
        assert_eq!(report.reread_paths, vec!["src/a.ts".to_owned()]);
        assert_eq!(report.window_turns, COMPACTION_QUALITY_WINDOW_TURNS);
        assert!(quality.tick().is_none());
    }
}
