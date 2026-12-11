//! 回合与 `meow-context` 之间的适配层：轮首裁剪、请求前缀快照、用量侧缓存诊断。
//!
//! 对应 Node 的两段代码，顺序与条件逐条对齐：
//!
//! | 时机 | Node | 这里 |
//! |---|---|---|
//! | 每轮请求前 | `agent-loop.ts:321-360`（`repairToolPairs` → 输出预算 → `trimMessages` → 再钳制 → 不可压缩则抛） | [`prepare_request`] |
//! | 请求前（`stream()` 内） | `runtime.ts:4970` → `noteRequestStart`（`runtime.ts:4675-4715`） | [`TurnGovernance::begin_request`] |
//! | 用量回调 | `runtime.ts:5225-5258`（`classifyCache` + `emittedCacheStates` 去重） | [`TurnGovernance::diagnose`] |
//!
//! 三块都只依赖 `meow-context` 的纯函数（那批已逐字节对齐），这里负责把它们接到
//! 回合的**实际请求字节**上：裁剪后的消息列表要继续用于后续轮次，钳制后的
//! `maxTokens` 要进请求体，前缀快照要按「实际发送的 tools + system」算。
//!
//! 压缩（`compaction.ts` 的摘要请求）需要另发一次模型调用，不在本模块范围；接入点见
//! [`TurnGovernance::diagnose`] 之后 `turn.rs` 的溢出分支。

use std::collections::BTreeMap;

use meow_context::budget::{CONTEXT_SAFETY_TOKENS, clamp_output_tokens};
use meow_context::cache_diagnostics::{
    ApiFormat, CacheObservation, CacheOptions, CacheState, CacheTtl, classify_cache,
    resolve_min_cacheable_tokens,
};
use meow_context::compaction::{ContextUsageAnchor, estimate_request_input_tokens};
use meow_context::estimate::{
    PromptTooLargeError, estimate_messages_tokens, estimate_tool_definitions_tokens,
};
use meow_context::js;
use meow_context::messages::repair_tool_pairs;
use meow_context::prefix::{
    PrefixSnapshot, diff_prefix, fingerprint_tools, prefix_change_segments, prefix_hash,
    prefix_request_key,
};
use meow_context::trim::trim_messages;
use meow_protocol::TokenUsage;
use meow_providers::cache_plan::resolve_cache_plan;
use serde_json::{Number, Value};

/// 一枚请求的装配结果（`agent-loop.ts` 里 `stream()` 的入参）。
#[derive(Debug, Clone, PartialEq)]
pub struct PreparedRequest {
    /// 裁剪 / 修配对之后**实际要发**的消息列表；后续轮次要在这份基础上继续追加
    pub messages: Vec<Value>,
    /// 真正发出去的 provider：`maxTokens` 已换成钳制后的输出预算
    pub provider: Value,
    /// 钳制后的输出预算（`max_tokens`）
    pub max_tokens: f64,
}

/// 轮首治理（↔ `agent-loop.ts:321-360`）。
///
/// 顺序不能换：
/// 1. `repairToolPairs` 无条件执行（没配窗口也要修，否则 Anthropic 直接 400）；
/// 2. 输出预算先按裁剪前的输入收紧一次；
/// 3. 有 `contextWindow` 才裁剪，裁完再按实际输入重算输出预算；
/// 4. 裁完仍放不下 → `PromptTooLargeError`（Node 由宿主升级到压缩，本批不接）。
pub fn prepare_request(
    provider: &Value,
    messages: &[Value],
    tools: &[Value],
    anchor: Option<&ContextUsageAnchor>,
) -> Result<PreparedRequest, PromptTooLargeError> {
    let mut messages = repair_tool_pairs(messages);
    // 工具 schema 每轮都随请求发送：预算必须把它一起扣掉。同一轮内只取一次，
    // 估算与请求看到的是同一份快照（Node 的 `roundTools`）。
    let tool_tokens = estimate_tool_definitions_tokens(&Value::Array(tools.to_vec()));
    let mut max_tokens = clamp_output_tokens(
        provider,
        estimate_request_input_tokens(&messages, anchor, tool_tokens),
        None,
    );
    if let Some(window) = context_window(provider) {
        messages = trim_messages(&messages, window, Some(max_tokens), tool_tokens);
        max_tokens = clamp_output_tokens(
            provider,
            estimate_request_input_tokens(&messages, anchor, tool_tokens),
            None,
        );
        // 当前 user 回合/附件本身不可压缩：继续发只会撞服务商溢出。
        // 工具定义是固定开销，不参与「本回合能否压缩」的判定。
        let irreducible = estimate_messages_tokens(&messages);
        if irreducible + max_tokens + CONTEXT_SAFETY_TOKENS > window {
            return Err(PromptTooLargeError::new(irreducible, max_tokens, window));
        }
    }
    Ok(PreparedRequest {
        messages,
        provider: provider_with_max_tokens(provider, max_tokens),
        max_tokens,
    })
}

/// `provider.contextWindow` 的**真值**判定：`undefined` / `null` / `0` / `NaN` 都算没有窗口。
fn context_window(provider: &Value) -> Option<f64> {
    let window = provider.get("contextWindow").map(js::to_number)?;
    (!window.is_nan() && window != 0.0).then_some(window)
}

/// `{ ...provider, maxTokens }`：JS 的 number 没有整数/浮点之分，1024 要写成 `1024`。
fn provider_with_max_tokens(provider: &Value, max_tokens: f64) -> Value {
    let mut provider = provider.clone();
    if let Value::Object(object) = &mut provider {
        object.insert("maxTokens".to_owned(), js_number(max_tokens));
    }
    provider
}

fn js_number(value: f64) -> Value {
    if value.is_finite() && value.fract() == 0.0 && value.abs() <= 9_007_199_254_740_992.0 {
        Value::Number(Number::from(value as i64))
    } else {
        Number::from_f64(value)
            .map(Value::Number)
            .unwrap_or(Value::Null)
    }
}

/// 上一次请求的前缀基线（`runtime.ts` 的 `providerRequestMeta` 条目）。
#[derive(Debug, Clone, PartialEq)]
pub struct PrefixBaseline {
    /// `${toolsFingerprint}|${sha1(systemTexts.join("\n")).slice(0,16)}`
    pub key: String,
    pub at_ms: f64,
    pub snapshot: PrefixSnapshot,
}

/// 本次请求的前缀信息（`runtime.ts:1362` 的 `currentRequest`）。
#[derive(Debug, Clone, PartialEq)]
pub struct CurrentRequest {
    pub session_id: String,
    pub provider_id: String,
    pub key: String,
    pub same_prefix: bool,
    pub had_previous: bool,
    pub idle_ms: f64,
    pub changed_segments: Vec<String>,
}

/// 回合内的治理状态：前缀基线、用量锚点、已发出的缓存状态。
///
/// Node 把这些挂在 runtime 上（跨回合）；这里一回合一份，跨回合的基线由宿主经
/// [`crate::turn::TurnHost::prefix_baseline`] / [`crate::turn::TurnHost::store_prefix_baseline`]
/// 提供（默认不接：没有基线时按「本回合第一次请求」处理）。
#[derive(Debug, Clone)]
pub struct TurnGovernance {
    session_id: String,
    provider_id: String,
    /// `sessionId:providerId` → 上一次请求的基线（回合内）
    baselines: BTreeMap<String, PrefixBaseline>,
    current: Option<CurrentRequest>,
    usage_anchor: Option<ContextUsageAnchor>,
    /// `emittedCacheStates`：同一状态不重复发 reason
    emitted: BTreeMap<String, CacheState>,
}

impl TurnGovernance {
    pub fn new(session_id: impl Into<String>, provider_id: impl Into<String>) -> Self {
        Self {
            session_id: session_id.into(),
            provider_id: provider_id.into(),
            baselines: BTreeMap::new(),
            current: None,
            usage_anchor: None,
            emitted: BTreeMap::new(),
        }
    }

    /// `host.usageAnchor()`：上一轮服务商报告的真实输入与它覆盖到的消息条数。
    pub fn usage_anchor(&self) -> Option<&ContextUsageAnchor> {
        self.usage_anchor.as_ref()
    }

    /// `recordUsage` 里的锚点重置：`{ inputTokens, messageCount: session.effectiveMessages.length }`。
    ///
    /// `message_count` 数的是**整份会话**（未裁剪）里的非 system 消息，不是本轮请求的消息数 ——
    /// 两者在裁剪后就对不上了，`estimateRequestInputTokens` 正是靠越界判定丢弃失效锚点。
    pub fn set_usage_anchor(&mut self, input_tokens: f64, message_count: f64) {
        self.usage_anchor = Some(ContextUsageAnchor {
            input_tokens,
            message_count,
        });
    }

    /// 锚点失效（`this.usageAnchor = null`）：压缩/纪要改写了请求组成，旧的真实用量不再代表当前上下文。
    pub fn clear_usage_anchor(&mut self) {
        self.usage_anchor = None;
    }

    /// 请求前置记录（↔ `noteRequestStart`）：按**实际发送的** tools + system 算分段前缀指纹。
    ///
    /// `host_baseline` 是宿主给的跨回合基线（默认 `None`）；回合内的上一次请求优先。
    /// `now_ms` 为 `None` 时不算空闲时长（`idleMs` 恒 0，TTL 逐出分支不参与判定）。
    pub fn begin_request(
        &mut self,
        provider: &Value,
        messages: &[Value],
        tools: &[Value],
        host_baseline: Option<PrefixBaseline>,
        now_ms: Option<f64>,
    ) -> PrefixBaseline {
        let system_texts: Vec<String> = messages
            .iter()
            .filter(|message| message.get("role").and_then(Value::as_str) == Some("system"))
            .filter_map(|message| message.get("content"))
            .filter(|content| js::truthy(content))
            .map(|content| content.as_str().unwrap_or_default().to_owned())
            .collect();
        let tools_fingerprint = fingerprint_tools(tools);
        let snapshot = PrefixSnapshot {
            tools: tools_fingerprint.clone(),
            // 逐段指纹：掉缓存时能说清是「第几条 system 变了」
            system: system_texts.iter().map(|text| prefix_hash(text)).collect(),
            // 逐工具指纹：能直接报「哪个工具的描述/参数变了」
            tool_names: Some(
                tools
                    .iter()
                    .map(|tool| tool_name(tool).to_owned())
                    .collect::<Vec<_>>(),
            ),
            tool_hashes: Some(
                tools
                    .iter()
                    .map(|tool| prefix_hash(&js::stringify(tool_function(tool))))
                    .collect(),
            ),
            // 缓存计划元信息（profile / ttl / 断点 / 会话键）不参与内容前缀判定；
            // `meow-providers` 没导出这几项的字符串形态，这里按「不记」处理。
            meta: None,
        };
        let key = prefix_request_key(&tools_fingerprint, &system_texts);
        let provider_id = provider
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or(&self.provider_id)
            .to_owned();
        let baseline_key = format!("{}:{}", self.session_id, provider_id);
        let previous = self.baselines.get(&baseline_key).cloned().or(host_baseline);
        let diff = diff_prefix(previous.as_ref().map(|entry| &entry.snapshot), &snapshot);
        let same_prefix = previous.as_ref().is_some_and(|entry| entry.key == key);
        let idle_ms = previous
            .as_ref()
            .and_then(|entry| now_ms.map(|now| now - entry.at_ms))
            .unwrap_or(0.0);
        let changed_segments = previous
            .as_ref()
            .filter(|entry| entry.key != key)
            .map(|_| prefix_change_segments(&diff))
            .unwrap_or_default();
        self.current = Some(CurrentRequest {
            session_id: self.session_id.clone(),
            provider_id,
            key: key.clone(),
            same_prefix,
            had_previous: previous.is_some(),
            idle_ms,
            changed_segments,
        });
        let baseline = PrefixBaseline {
            key,
            at_ms: now_ms.unwrap_or(0.0),
            snapshot,
        };
        self.baselines.insert(baseline_key, baseline.clone());
        baseline
    }

    /// 用量回调里的缓存诊断（↔ `recordUsage` 的 `classifyCache` 段）。
    ///
    /// 返回 `None` = 本次请求不在诊断范围内（Node 要求 `usage.inputTokens !== undefined`）。
    /// `Some` 的第二个元素是**已经过 `emittedCacheStates` 去重**的 reason。
    pub fn diagnose(
        &mut self,
        provider: &Value,
        usage: &TokenUsage,
    ) -> Option<(CacheState, Option<String>)> {
        let input_tokens = usage.input_tokens?;
        let request = self.current.as_ref()?;
        let protocol = api_format(provider);
        let model = provider
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let plan = resolve_cache_plan(provider, false);
        let verdict = classify_cache(
            &CacheObservation {
                protocol,
                // 用解析后的实际 TTL（auto 已按节奏与端点白名单定档），非 Anthropic 协议
                // 没打 `cache_control` 时只作诊断期望值
                cache_ttl: plan.enabled.then(|| {
                    if plan.ttl == "1h" {
                        CacheTtl::OneHour
                    } else {
                        CacheTtl::FiveMinutes
                    }
                }),
                cache_read_tokens: usage.cache_read_tokens.map(f64::from),
                cache_write_tokens: usage.cache_write_tokens.map(f64::from),
                input_tokens: Some(f64::from(input_tokens)),
                prefix_changed: request.had_previous && !request.same_prefix,
                changed_segments: (!request.changed_segments.is_empty())
                    .then(|| request.changed_segments.clone()),
                had_same_prefix_before: request.same_prefix,
                idle_ms: request.idle_ms,
            },
            // 最小可缓存长度按模型分档：固定 2048 在低档模型上漏报、在高档模型上虚警
            CacheOptions {
                min_cacheable_tokens: Some(resolve_min_cacheable_tokens(protocol, model)),
            },
        );
        // 前缀变了就值得解释一次（哪怕状态没变）；同状态重复则不再刷 reason
        let mutated = request.had_previous && !request.same_prefix;
        let state_key = format!("{}:{}", self.session_id, self.provider_id);
        let state_changed = self.emitted.get(&state_key) != Some(&verdict.state);
        self.emitted.insert(state_key, verdict.state);
        let reason = if mutated || state_changed {
            verdict.reason
        } else {
            None
        };
        Some((verdict.state, reason))
    }
}

fn tool_function(tool: &Value) -> &Value {
    tool.get("function").unwrap_or(&Value::Null)
}

fn tool_name(tool: &Value) -> &str {
    tool_function(tool)
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default()
}

/// provider 的协议 → `classifyCache` 的 `ApiFormat`（↔ `cache-diagnostics.ts` 的 `ApiFormat`）。
pub fn api_format(provider: &Value) -> ApiFormat {
    match provider.get("protocol").and_then(Value::as_str) {
        Some("anthropic-messages") => ApiFormat::AnthropicMessages,
        Some("openai-responses") => ApiFormat::OpenAiResponses,
        Some("openai-chat-completions") => ApiFormat::OpenAiChatCompletions,
        _ => ApiFormat::OpenAiChatCompletions,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn provider() -> Value {
        json!({
            "id": "p",
            "protocol": "openai-chat-completions",
            "model": "m",
            "maxTokens": 1024,
            "contextWindow": 4000,
        })
    }

    fn tool() -> Value {
        json!({"type": "function", "function": {"name": "read_file", "description": "read", "parameters": {"type": "object"}}})
    }

    fn message(role: &str, content: String) -> Value {
        json!({ "role": role, "content": content })
    }

    fn usage(input: u32) -> TokenUsage {
        TokenUsage {
            input_tokens: Some(input),
            uncached_input_tokens: None,
            output_tokens: None,
            cache_read_tokens: None,
            cache_write_tokens: None,
        }
    }

    #[test]
    fn prepare_trims_old_units_and_reports_clamped_tokens() {
        // 每条约 1000 token：首轮粗钳制就会撞 256 的下限（溢出），裁剪才会真的丢单元
        let history: Vec<Value> = (0..8)
            .map(|index| message("assistant", format!("{index}{}", "x".repeat(4000))))
            .collect();
        let mut messages = vec![message("system", "SYS".to_owned())];
        messages.extend(history);
        messages.push(message("user", "latest".to_owned()));
        let prepared = prepare_request(&provider(), &messages, &[tool()], None).expect("不该溢出");
        assert!(
            prepared.messages.len() < messages.len(),
            "超预算时应当丢单元"
        );
        assert!(
            prepared.messages.last().unwrap()["content"] == json!("latest"),
            "最后一个真实 user 之后必须整体保留"
        );
        assert!(prepared.max_tokens > 0.0 && prepared.max_tokens <= 1024.0);
        assert_eq!(
            prepared.provider["maxTokens"],
            json!(prepared.max_tokens as i64)
        );
    }

    #[test]
    fn prepare_keeps_short_history_verbatim_and_within_budget() {
        let messages = vec![
            message("system", "SYS".to_owned()),
            message("user", "hi".to_owned()),
        ];
        let prepared = prepare_request(&provider(), &messages, &[tool()], None).expect("不该溢出");
        assert_eq!(prepared.messages, messages);
        assert_eq!(prepared.max_tokens, 1024.0);
    }

    #[test]
    fn prepare_without_context_window_keeps_configured_budget() {
        let provider = json!({"id": "p", "protocol": "openai-chat-completions", "model": "m", "maxTokens": 512});
        let messages = vec![message("user", "x".repeat(100_000))];
        let prepared = prepare_request(&provider, &messages, &[], None).expect("没有窗口就不裁剪");
        assert_eq!(prepared.messages, messages);
        assert_eq!(prepared.max_tokens, 512.0);
    }

    #[test]
    fn prepare_rejects_when_current_turn_alone_overflows() {
        let messages = vec![message("user", "x".repeat(200_000))];
        let error = prepare_request(&provider(), &messages, &[], None).expect_err("应当拒绝");
        assert_eq!(error.name(), "PromptTooLargeError");
        assert_eq!(error.context_window, 4000.0);
    }

    #[test]
    fn prepare_clamps_output_budget_to_the_remaining_window() {
        // 单条 user 约 2000 token：4000 - 2000 - 1024 余量 = 972，装得下但小于配置的 1024
        let messages = vec![message("user", "x".repeat(8_000))];
        let prepared = prepare_request(&provider(), &messages, &[], None).expect("不该溢出");
        assert_eq!(prepared.max_tokens, 972.0);
        assert_eq!(prepared.provider["maxTokens"], json!(972));
    }

    #[test]
    fn begin_request_tracks_prefix_across_rounds() {
        let mut governance = TurnGovernance::new("s", "p");
        let messages = vec![message("system", "SYS".to_owned())];
        let first = governance.begin_request(&provider(), &messages, &[tool()], None, Some(1000.0));
        let empty = TokenUsage {
            input_tokens: None,
            uncached_input_tokens: None,
            output_tokens: None,
            cache_read_tokens: None,
            cache_write_tokens: None,
        };
        assert!(
            governance.diagnose(&provider(), &empty).is_none(),
            "没有 inputTokens 不做诊断"
        );

        let usage = usage(5000);
        let (state, reason) = governance.diagnose(&provider(), &usage).expect("应当诊断");
        assert_eq!(state, CacheState::Unknown);
        assert_eq!(reason.as_deref(), Some("not_reported"));

        let second =
            governance.begin_request(&provider(), &messages, &[tool()], None, Some(4000.0));
        assert_eq!(second.key, first.key);
        // 同一状态不重复发 reason；前缀没变也不解释
        let (state, reason) = governance.diagnose(&provider(), &usage).expect("应当诊断");
        assert_eq!(state, CacheState::Unknown);
        assert_eq!(reason, None);
    }

    #[test]
    fn begin_request_reports_changed_segments_when_system_changes() {
        let mut governance = TurnGovernance::new("s", "p");
        let before = vec![message("system", "SYS".to_owned())];
        governance.begin_request(&provider(), &before, &[tool()], None, Some(1000.0));
        let mut after = before.clone();
        after[0] = message("system", "SYS v2".to_owned());
        governance.begin_request(&provider(), &after, &[tool()], None, Some(2000.0));
        let (state, reason) = governance
            .diagnose(
                &provider(),
                &TokenUsage {
                    input_tokens: Some(5000),
                    uncached_input_tokens: None,
                    output_tokens: None,
                    cache_read_tokens: Some(0),
                    cache_write_tokens: None,
                },
            )
            .expect("应当诊断");
        assert_eq!(state, CacheState::Cold);
        assert_eq!(reason.as_deref(), Some("prefix_changed:system[0]"));
    }

    #[test]
    fn idle_beyond_ttl_is_evicted_for_anthropic() {
        let mut governance = TurnGovernance::new("s", "p");
        let anthropic = json!({
            "id": "a",
            "protocol": "anthropic-messages",
            "baseUrl": "https://api.anthropic.com",
            "model": "claude-sonnet-4-5",
            "maxTokens": 1024,
        });
        let messages = vec![message("system", "SYS".to_owned())];
        governance.begin_request(&anthropic, &messages, &[tool()], None, Some(0.0));
        governance.begin_request(&anthropic, &messages, &[tool()], None, Some(400_000.0));
        let (state, reason) = governance
            .diagnose(
                &anthropic,
                &TokenUsage {
                    input_tokens: Some(5000),
                    uncached_input_tokens: None,
                    output_tokens: None,
                    cache_read_tokens: Some(0),
                    cache_write_tokens: Some(0),
                },
            )
            .expect("应当诊断");
        assert_eq!(state, CacheState::Evicted);
        assert_eq!(reason.as_deref(), Some("idle_exceeded_ttl"));
    }
}
