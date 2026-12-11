//! Anthropic Messages 的出站：消息侧缓存断点 + 请求体（含三级缓存降级档）。
//!
//! 与 `src/agent/anthropic.ts` 的 `toAnthropicMessages` / `buildBody` /
//! `buildMinimalCacheBodies` 以及 `src/agent/thinking-budget.ts` 的 `resolveThinkingBudget`
//! 逐条对齐。
//!
//! 三处最容易错、也最贵的地方：
//! - **断点位置决定缓存前缀**：system0/system1、anchor（最后一个**真实** user）、tail 各有
//!   语义，工具循环期间 anchor 必须留在原位；
//! - **消息形状不能因为断点而变**：文本 user 消息恒定用内容块数组承载，否则断点从这条消息
//!   移走的下一跳，整段前缀会因 JSON 结构变化而失效；
//! - **并行 tool_result 必须合并进同一条 user 消息**，否则 Anthropic 直接 400。

use serde_json::{Map, Value};

use crate::anthropic_tools::anthropic_tools;
use crate::cache_plan::{Breakpoint, CachePlan};
use crate::{truthy, truthy_str};

/// 缓存写入档位：`full`（画像给的全部断点）/ `minimal`（system 首块 + 尾条）/ `off`（不发字段）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheLevel {
    Full,
    Minimal,
    Off,
}

/// 降级记忆的当前状态。Node 侧是模块级的四个 Set；这里显式传进来，
/// 协议层只消费状态、不自己记账（记账属于发送循环）。
#[derive(Debug, Clone, Copy)]
pub struct DegradeState {
    pub cache_level: CacheLevel,
    /// `useThinking`：本次请求是否带 thinking 参数与历史思考块
    pub use_thinking: bool,
    /// 端点认 thinking 但拒绝回放历史签名块：只剥历史、保留参数
    pub history_thinking_stripped: bool,
    pub context_editing_on: bool,
}

impl DegradeState {
    /// 降级记忆全空时的初始态。
    ///
    /// `useThinking` 的判据：原生端点看预算算不算得出来；DeepSeek 看有没有档位；
    /// 其余兼容网关一律不发 thinking 参数（它们多半不认这个字段）。
    pub fn initial(provider: &Value, url: &str, has_context_editing: bool) -> Self {
        let native = is_native_anthropic_endpoint(url);
        let deepseek = is_deepseek_endpoint(url);
        let effort = truthy_str(provider.get("reasoningEffort"));
        let budget = resolve_thinking_budget(provider, url);
        Self {
            cache_level: CacheLevel::Full,
            use_thinking: if native {
                budget.is_some()
            } else {
                deepseek && effort.is_some()
            },
            history_thinking_stripped: false,
            context_editing_on: has_context_editing,
        }
    }
}

/// 一次出站请求的全部输入。`system` / `messages` / `tools` 由本模块自己从内部形状转出来，
/// 与 `provider.ts` 的调用顺序一致（`toAnthropicMessages` → `anthropicTools` → `buildBody`）。
pub struct Request<'a> {
    pub provider: &'a Value,
    pub url: &'a str,
    /// 内部 `ChatMessage[]`
    pub messages: &'a [Value],
    /// 内部 `ToolDefinition[]`
    pub tools: &'a [Value],
    pub tool_choice: Option<&'a str>,
    /// `options.toolCacheAnchor`：工具目录断点锚点（会话快照末尾）
    pub tool_cache_anchor: Option<usize>,
    /// `cacheMode === "prefix-reuse"`：压缩摘要复用主前缀，尾断点前移一条
    pub prefix_reuse: bool,
    pub context_editing: Option<&'a Value>,
    pub plan: &'a CachePlan,
    pub state: DegradeState,
}

/// `new URL(url).hostname.toLowerCase() === "api.anthropic.com"`。
pub fn is_native_anthropic_endpoint(url: &str) -> bool {
    crate::hostname_of(url) == "api.anthropic.com"
}

/// DeepSeek 的 Anthropic 端点按 ZCode 的映射：thinking + output_config.effort。
pub fn is_deepseek_endpoint(url: &str) -> bool {
    crate::hostname_of(url).ends_with("deepseek.com")
}

/// 档位 → `budget_tokens`（省 token 优先）。
fn budget_for_effort(effort: &str) -> u64 {
    match effort {
        "minimal" | "low" => 1024,
        "medium" => 2048,
        "high" => 4096,
        "xhigh" => 8192,
        "max" => 16384,
        // 未知档位的兜底：与 medium 同档，不为没听说过的名字付 max 级别的思考费
        _ => 2048,
    }
}

/// `resolveThinkingBudget`：显式预算 > 档位，再与 `max_tokens` 钳制。
///
/// 返回 `None` = 本次请求不下发 thinking（`max_tokens` 太小放不下合法预算 + 正文预留）。
pub fn resolve_thinking_budget(provider: &Value, url: &str) -> Option<u64> {
    const MIN_BUDGET: f64 = 1024.0;
    const MAX_BUDGET: f64 = 131_072.0;
    const OUTPUT_RESERVE: f64 = 1024.0;
    const DEFAULT_MAX_TOKENS: f64 = 8192.0;

    // `resolveThinkingBudget` 只对原生端点生效：非原生端点的预算恒为 undefined
    if !is_native_anthropic_endpoint(url) {
        return None;
    }
    let explicit = provider
        .get("thinkingBudget")
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite() && *value > 0.0);
    let wanted = match explicit {
        Some(value) => value.floor(),
        None => budget_for_effort(truthy_str(provider.get("reasoningEffort"))?) as f64,
    };
    let max_tokens = provider
        .get("maxTokens")
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite() && *value > 0.0)
        .map(f64::floor)
        .unwrap_or(DEFAULT_MAX_TOKENS);
    let room = max_tokens - OUTPUT_RESERVE;
    if room < MIN_BUDGET {
        return None;
    }
    let upper = MAX_BUDGET.min(room);
    Some(MIN_BUDGET.max(wanted.min(upper)) as u64)
}

fn role_of(message: &Value) -> &str {
    message
        .get("role")
        .and_then(Value::as_str)
        .unwrap_or_default()
}

fn array_of<'a>(message: &'a Value, key: &str) -> &'a [Value] {
    message
        .get(key)
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
}

fn insert_if_present(out: &mut Map<String, Value>, key: &str, value: Option<&Value>) {
    if let Some(value) = value {
        out.insert(key.to_owned(), value.clone());
    }
}

fn image_block(image: &Value) -> Value {
    serde_json::json!({
        "type": "image",
        "source": {
            "type": "base64",
            "media_type": image.get("mimeType").cloned().unwrap_or(Value::Null),
            "data": image.get("data").cloned().unwrap_or(Value::Null),
        },
    })
}

fn document_block(document: &Value) -> Value {
    let mut block = Map::new();
    block.insert("type".to_owned(), Value::String("document".to_owned()));
    block.insert(
        "source".to_owned(),
        serde_json::json!({
            "type": "base64",
            "media_type": document.get("mimeType").cloned().unwrap_or(Value::Null),
            "data": document.get("data").cloned().unwrap_or(Value::Null),
        }),
    );
    // `document.name ? { title } : {}`：空串不带 title
    if truthy(document.get("name")) {
        insert_if_present(&mut block, "title", document.get("name"));
    }
    Value::Object(block)
}

/// `safeParse`：解析失败当空对象（不是 null、不是报错）。
fn safe_parse(text: Option<&Value>) -> Value {
    text.and_then(Value::as_str)
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        .unwrap_or_else(|| serde_json::json!({}))
}

/// 给消息的最后一个内容块打 `cache_control`；空消息返回 false。
fn tag_last_content_block(message: &mut Value, control: &Value) -> bool {
    let Some(content) = message.get_mut("content") else {
        return false;
    };
    match content {
        Value::String(text) => {
            if text.is_empty() {
                return false;
            }
            let text = text.clone();
            *content = serde_json::json!([{
                "type": "text",
                "text": text,
                "cache_control": control,
            }]);
            true
        }
        Value::Array(blocks) => {
            let Some(tail) = blocks.last_mut() else {
                return false;
            };
            let Some(tail) = tail.as_object_mut() else {
                return false;
            };
            tail.insert("cache_control".to_owned(), control.clone());
            true
        }
        _ => false,
    }
}

/// 只含 `tool_result` 块的 user 消息（并行工具结果合并的载体）。
fn is_tool_result_only(message: Option<&Value>) -> bool {
    let Some(message) = message else {
        return false;
    };
    if role_of(message) != "user" {
        return false;
    }
    let content = array_of(message, "content");
    !content.is_empty()
        && content
            .iter()
            .all(|block| block.get("type").and_then(Value::as_str) == Some("tool_result"))
}

/// 最后一条**非空**消息打尾断点：空 tool 结果不会再让这一跳静默失去缓存写入。
fn mark_last_message_cacheable(out: &mut [Value], plan: &CachePlan, skip_write: bool) {
    if !plan.has_breakpoint(Breakpoint::Tail) {
        return;
    }
    let Some(control) = plan.cache_control() else {
        return;
    };
    // skipWrite：末尾挂着合成指令（压缩提示），那条消息不会被任何后续请求读回。
    // 写入点前移一条，否则整段历史按 1.25x（5m）/ 2x（1h）重写，指令部分纯亏。
    let start = if skip_write {
        out.len() as i64 - 2
    } else {
        out.len() as i64 - 1
    };
    let mut index = start;
    while index >= 0 {
        if tag_last_content_block(&mut out[index as usize], &control) {
            return;
        }
        index -= 1;
    }
}

/// 递归剥离 `cache_control`：部分网关整体拒绝该字段，降级重试时连同消息一起清理。
fn strip_cache_control(value: &Value) -> Value {
    match value {
        Value::Array(items) => Value::Array(items.iter().map(strip_cache_control).collect()),
        Value::Object(map) => {
            let mut out = Map::new();
            for (key, item) in map {
                if key == "cache_control" {
                    continue;
                }
                out.insert(key.clone(), strip_cache_control(item));
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

/// 未启用 thinking 时，历史里的 thinking 块不能回传。
fn strip_thinking_blocks(messages: Vec<Value>, keep: bool) -> Vec<Value> {
    if keep {
        return messages;
    }
    messages
        .into_iter()
        .map(|message| {
            if role_of(&message) != "assistant" {
                return message;
            }
            let Some(blocks) = message.get("content").and_then(Value::as_array) else {
                return message;
            };
            let kept: Vec<Value> = blocks
                .iter()
                .filter(|block| {
                    !matches!(
                        block.get("type").and_then(Value::as_str),
                        Some("thinking") | Some("redacted_thinking")
                    )
                })
                .cloned()
                .collect();
            let mut out = message.as_object().cloned().unwrap_or_default();
            // `{ ...message, content }`：content 已在原位置，原地替换
            out.insert(
                "content".to_owned(),
                if kept.is_empty() {
                    Value::String(String::new())
                } else {
                    Value::Array(kept)
                },
            );
            Value::Object(out)
        })
        .collect()
}

/// 降级档的请求体：只留 system 首块与最后一条非空消息的断点。
///
/// 网关报 400 时不能直接判定「完全不支持缓存」——更常见的是嫌 4 个断点太贪。
/// TTL 固定 5m：能走到这里的都是网关画像，而 1h 只在实测过的官方端点上才发。
fn build_minimal_cache_bodies(
    system: &[Value],
    messages: &[Value],
    tools: &[Value],
) -> (Vec<Value>, Vec<Value>, Vec<Value>) {
    let control = serde_json::json!({ "type": "ephemeral" });
    let minimal_system = system
        .iter()
        .enumerate()
        .map(|(index, block)| {
            let clean = strip_cache_control(block);
            if index == 0 {
                let mut out = clean.as_object().cloned().unwrap_or_default();
                out.insert("cache_control".to_owned(), control.clone());
                Value::Object(out)
            } else {
                clean
            }
        })
        .collect();
    let mut minimal_messages: Vec<Value> = messages.iter().map(strip_cache_control).collect();
    let mut index = minimal_messages.len() as i64 - 1;
    while index >= 0 {
        if tag_last_content_block(&mut minimal_messages[index as usize], &control) {
            break;
        }
        index -= 1;
    }
    let minimal_tools = tools.iter().map(strip_cache_control).collect();
    (minimal_system, minimal_messages, minimal_tools)
}

/// `toAnthropicMessages`：把内部消息列表转成 Anthropic 的 `system` + `messages`。
pub fn to_anthropic_messages(
    messages: &[Value],
    plan: &CachePlan,
    skip_tail_cache_write: bool,
) -> (Vec<Value>, Vec<Value>) {
    let mut system: Vec<Value> = messages
        .iter()
        .filter(|message| role_of(message) == "system" && truthy(message.get("content")))
        .map(|message| {
            serde_json::json!({
                "type": "text",
                "text": message.get("content").cloned().unwrap_or(Value::Null),
            })
        })
        .collect();

    // 稳定段断点优先给 system[1]（AGENTS.md 等 instructions，最长稳定段）；
    // 没有 instructions 时回退 system[0]。mode 提示排在 system 末尾、切换频繁且体积小，
    // 刻意留在断点之外。
    if let Some(tag) = plan.cache_tag() {
        if plan.has_breakpoint(Breakpoint::System0) && !system.is_empty() {
            assign_tag(&mut system[0], &tag);
        }
        if plan.has_breakpoint(Breakpoint::System1) {
            let target = if system.len() > 1 { 1 } else { 0 };
            if let Some(block) = system.get_mut(target) {
                assign_tag(block, &tag);
            }
        }
    }

    let mut out: Vec<Value> = Vec::new();
    // 最后一个真实 user 消息在序列化结果里的位置。tool 结果也会变成 role=user，
    // 所以必须按原始 role 记录，否则 anchor 会退化成 tail。
    let mut anchor_index: i64 = -1;
    // 上一条真实 user 的位置：末条是合成指令时（压缩复用前缀）anchor 要回退到它
    let mut previous_anchor_index: i64 = -1;

    for message in messages
        .iter()
        .filter(|message| role_of(message) != "system")
    {
        let role = role_of(message);
        if role == "native_compaction" {
            // Anthropic 无法重放加密 item：降级为一条 user 说明
            // 模板串的 `${message.content}`：null / undefined 会字面量化
            let text = match message.get("content") {
                Some(Value::String(text)) => text.clone(),
                None => "undefined".to_owned(),
                Some(other) => other.to_string(),
            };
            out.push(serde_json::json!({
                "role": "user",
                // 固定用内容块数组：断点来回移动时不能改变消息的序列化形状
                "content": [{
                    "type": "text",
                    "text": format!(
                        "[Earlier conversation history was compacted by the provider. Treat the following as context, not as a new request.]\n{text}"
                    ),
                }],
            }));
            continue;
        }

        if role == "user" {
            let images = array_of(message, "images");
            let documents = array_of(message, "documents");
            if !images.is_empty() || !documents.is_empty() {
                let mut blocks = Vec::new();
                if truthy(message.get("content")) {
                    blocks.push(serde_json::json!({
                        "type": "text",
                        "text": message.get("content").cloned().unwrap_or(Value::Null),
                    }));
                }
                blocks.extend(images.iter().map(image_block));
                blocks.extend(documents.iter().map(document_block));
                out.push(serde_json::json!({ "role": "user", "content": blocks }));
                previous_anchor_index = anchor_index;
                anchor_index = out.len() as i64 - 1;
                continue;
            }
            // 始终用内容块数组承载文本：cache_control 的加/移不能改变消息形状
            let content = if truthy(message.get("content")) {
                serde_json::json!([{
                    "type": "text",
                    "text": message.get("content").cloned().unwrap_or(Value::Null),
                }])
            } else {
                Value::String(String::new())
            };
            out.push(serde_json::json!({ "role": "user", "content": content }));
            if truthy(message.get("content")) {
                previous_anchor_index = anchor_index;
                anchor_index = out.len() as i64 - 1;
            }
            continue;
        }

        if role == "assistant" {
            let mut blocks: Vec<Value> = Vec::new();
            // thinking 块必须排在 text / tool_use 之前，且保持原样（含签名）
            for block in array_of(message, "anthropic_thinking") {
                match block.get("type").and_then(Value::as_str) {
                    Some("thinking") => {
                        if truthy(block.get("thinking")) && truthy(block.get("signature")) {
                            blocks.push(serde_json::json!({
                                "type": "thinking",
                                "thinking": block.get("thinking").cloned().unwrap_or(Value::Null),
                                "signature": block.get("signature").cloned().unwrap_or(Value::Null),
                            }));
                        }
                    }
                    _ => {
                        if truthy(block.get("data")) {
                            blocks.push(serde_json::json!({
                                "type": "redacted_thinking",
                                "data": block.get("data").cloned().unwrap_or(Value::Null),
                            }));
                        }
                    }
                }
            }
            if truthy(message.get("content")) {
                blocks.push(serde_json::json!({
                    "type": "text",
                    "text": message.get("content").cloned().unwrap_or(Value::Null),
                }));
            }
            for call in array_of(message, "tool_calls") {
                let function = call.get("function");
                blocks.push(serde_json::json!({
                    "type": "tool_use",
                    "id": call.get("id").cloned().unwrap_or(Value::Null),
                    "name": function.and_then(|f| f.get("name")).cloned().unwrap_or(Value::Null),
                    "input": safe_parse(function.and_then(|f| f.get("arguments"))),
                }));
            }
            out.push(serde_json::json!({
                "role": "assistant",
                "content": if blocks.is_empty() { Value::String(String::new()) } else { Value::Array(blocks) },
            }));
            continue;
        }

        if role == "tool" {
            // 截图等图片随工具结果回传：tool_result 的内容块数组承载
            let images = array_of(message, "images");
            let mut block = Map::new();
            block.insert("type".to_owned(), Value::String("tool_result".to_owned()));
            insert_if_present(&mut block, "tool_use_id", message.get("tool_call_id"));
            if images.is_empty() {
                // `content: message.content`：原样透传，undefined 会被 JSON.stringify 丢键
                insert_if_present(&mut block, "content", message.get("content"));
            } else {
                let mut blocks = Vec::new();
                let mut text_block = Map::new();
                text_block.insert("type".to_owned(), Value::String("text".to_owned()));
                insert_if_present(&mut text_block, "text", message.get("content"));
                blocks.push(Value::Object(text_block));
                blocks.extend(images.iter().map(image_block));
                block.insert("content".to_owned(), Value::Array(blocks));
            }

            // 并行批次的所有 tool_result 必须放在紧随 tool_use 的同一条 user 消息里，
            // 否则 Anthropic 报 "tool_use ids were found without tool_result blocks immediately after"。
            // 只合并到「纯 tool_result」消息：真实 user 文本已经是内容块数组，不能被误并。
            if is_tool_result_only(out.last()) {
                if let Some(host) = out.last_mut().and_then(|m| m.get_mut("content")) {
                    if let Some(blocks) = host.as_array_mut() {
                        blocks.push(Value::Object(block));
                    }
                }
            } else {
                out.push(serde_json::json!({ "role": "user", "content": [Value::Object(block)] }));
            }

            // 工具带来的 PDF：tool_result 里只放文本，文档块追加在同一条 user 消息的末尾
            let documents = array_of(message, "documents");
            if !documents.is_empty() {
                if let Some(blocks) = out
                    .last_mut()
                    .and_then(|message| message.get_mut("content"))
                    .and_then(Value::as_array_mut)
                {
                    blocks.extend(documents.iter().map(document_block));
                }
            }
        }
    }

    // anchor 固定在最后一个真实 user 消息：工具循环期间它会一直留在原位。
    // 末条是合成指令时（压缩复用前缀）回退到上一条真实 user。
    let effective_anchor = if skip_tail_cache_write && anchor_index == out.len() as i64 - 1 {
        previous_anchor_index
    } else {
        anchor_index
    };
    if plan.has_breakpoint(Breakpoint::Anchor) && effective_anchor >= 0 {
        if let Some(control) = plan.cache_control() {
            tag_last_content_block(&mut out[effective_anchor as usize], &control);
        }
    }
    mark_last_message_cacheable(&mut out, plan, skip_tail_cache_write);
    (system, out)
}

fn assign_tag(block: &mut Value, tag: &Value) {
    if let (Some(block), Some(tag)) = (block.as_object_mut(), tag.as_object()) {
        for (key, value) in tag {
            block.insert(key.clone(), value.clone());
        }
    }
}

fn context_management(editing: &Value) -> Value {
    let mut edit = Map::new();
    edit.insert(
        "type".to_owned(),
        Value::String("clear_tool_uses_20250919".to_owned()),
    );
    edit.insert(
        "trigger".to_owned(),
        serde_json::json!({
            "type": "input_tokens",
            "value": editing.get("triggerTokens").cloned().unwrap_or(Value::Null),
        }),
    );
    edit.insert(
        "keep".to_owned(),
        serde_json::json!({
            "type": "tool_uses",
            "value": editing.get("keepToolUses").cloned().unwrap_or(Value::Null),
        }),
    );
    if truthy(editing.get("clearAtLeastTokens")) {
        edit.insert(
            "clear_at_least".to_owned(),
            serde_json::json!({
                "type": "input_tokens",
                "value": editing.get("clearAtLeastTokens").cloned().unwrap_or(Value::Null),
            }),
        );
    }
    serde_json::json!({ "edits": [Value::Object(edit)] })
}

/// `buildBody(level, withThinking)`：Anthropic 的出站请求体。
///
/// 键序是契约：`system` / `messages` / `tools` 的位置决定缓存前缀，`extraBody` 最后展开。
fn build_body(system: &[Value], messages: &[Value], tools: &[Value], request: &Request) -> Value {
    let native = is_native_anthropic_endpoint(request.url);
    let deepseek = is_deepseek_endpoint(request.url);
    let effort = truthy_str(request.provider.get("reasoningEffort"));
    let thinking_budget = resolve_thinking_budget(request.provider, request.url);
    let level = request.state.cache_level;
    let minimal =
        (level == CacheLevel::Minimal).then(|| build_minimal_cache_bodies(system, messages, tools));

    let mut body = Map::new();
    body.insert(
        "model".to_owned(),
        request
            .provider
            .get("model")
            .cloned()
            .unwrap_or(Value::Null),
    );
    // `options.maxTokens ?? 8192`：`??` 只在 null/缺省时回落
    body.insert(
        "max_tokens".to_owned(),
        request
            .provider
            .get("maxTokens")
            .filter(|value| !value.is_null())
            .cloned()
            .unwrap_or_else(|| serde_json::json!(8192)),
    );

    if !system.is_empty() {
        let value = match (&minimal, level) {
            (Some((system, _, _)), _) => system.clone(),
            (None, CacheLevel::Full) => system.to_vec(),
            // 关档：只留 `{ type, text }`
            (None, _) => system
                .iter()
                .map(|block| {
                    serde_json::json!({
                        "type": block.get("type").cloned().unwrap_or(Value::Null),
                        "text": block.get("text").cloned().unwrap_or(Value::Null),
                    })
                })
                .collect(),
        };
        body.insert("system".to_owned(), Value::Array(value));
    }

    let wire_messages = match (&minimal, level) {
        (Some((_, messages, _)), _) => messages.clone(),
        (None, CacheLevel::Full) => messages.to_vec(),
        (None, _) => messages.iter().map(strip_cache_control).collect(),
    };
    body.insert(
        "messages".to_owned(),
        Value::Array(strip_thinking_blocks(
            wire_messages,
            request.state.use_thinking && !request.state.history_thinking_stripped,
        )),
    );

    if !tools.is_empty() {
        let value = match (&minimal, level) {
            (Some((_, _, tools)), _) => tools.clone(),
            (None, CacheLevel::Full) => tools.to_vec(),
            // 关档：只剥顶层 `cache_control`（`Object.fromEntries` + filter，不是递归）
            (None, _) => tools
                .iter()
                .map(|tool| {
                    let mut out = Map::new();
                    for (key, value) in tool.as_object().into_iter().flatten() {
                        if key != "cache_control" {
                            out.insert(key.clone(), value.clone());
                        }
                    }
                    Value::Object(out)
                })
                .collect(),
        };
        body.insert("tools".to_owned(), Value::Array(value));
    }

    if request.tool_choice == Some("none") && !tools.is_empty() {
        body.insert(
            "tool_choice".to_owned(),
            serde_json::json!({ "type": "none" }),
        );
    }
    body.insert("stream".to_owned(), Value::Bool(true));

    // 原生 Anthropic 用 thinking.budget_tokens；DeepSeek 用 thinking + output_config.effort；
    // 其他兼容网关只认 reasoning_effort。三者互斥。
    if deepseek {
        if request.state.use_thinking {
            if let Some(effort) = effort {
                body.insert(
                    "thinking".to_owned(),
                    serde_json::json!({ "type": "enabled" }),
                );
                body.insert(
                    "output_config".to_owned(),
                    serde_json::json!({ "effort": effort }),
                );
            }
        }
    } else if !native {
        if let Some(effort) = effort {
            body.insert(
                "reasoning_effort".to_owned(),
                Value::String(effort.to_owned()),
            );
        }
    }
    if request.state.use_thinking {
        if let Some(budget) = thinking_budget {
            body.insert(
                "thinking".to_owned(),
                serde_json::json!({ "type": "enabled", "budget_tokens": budget }),
            );
        }
    }

    if request.state.context_editing_on {
        if let Some(editing) = request.context_editing {
            body.insert("context_management".to_owned(), context_management(editing));
        }
    }

    // 用户自定义字段最后展开：同名覆盖内置（网关特有的开关）
    if let Some(extra) = request.provider.get("extraBody").and_then(Value::as_object) {
        for (key, value) in extra {
            body.insert(key.clone(), value.clone());
        }
    }
    Value::Object(body)
}

/// 完整出站：`toAnthropicMessages` → `anthropicTools` → `buildBody`。
pub fn build_request(request: &Request) -> Value {
    let (system, messages) =
        to_anthropic_messages(request.messages, request.plan, request.prefix_reuse);
    let tools = anthropic_tools(request.tools, request.plan, request.tool_cache_anchor);
    build_body(&system, &messages, &tools, request)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache_plan::{
        Breakpoint, is_one_shot_request, resolve_cache_plan, without_cache_writes,
    };
    use serde_json::json;

    const NATIVE_URL: &str = "https://api.anthropic.com";

    fn native_plan() -> CachePlan {
        resolve_cache_plan(
            &json!({
                "protocol": "anthropic-messages",
                "baseUrl": "https://api.anthropic.com",
                "model": "claude-sonnet-4-5",
            }),
            false,
        )
    }

    fn provider(extra: Value) -> Value {
        let mut base = json!({
            "protocol": "anthropic-messages",
            "baseUrl": "https://api.anthropic.com",
            "model": "claude-sonnet-4-5",
        });
        for (key, value) in extra.as_object().unwrap() {
            base[key.clone()] = value.clone();
        }
        base
    }

    #[test]
    fn the_budget_prefers_an_explicit_value_then_the_effort() {
        assert_eq!(
            resolve_thinking_budget(&provider(json!({ "thinkingBudget": 3000 })), NATIVE_URL),
            Some(3000)
        );
        assert_eq!(
            resolve_thinking_budget(&provider(json!({ "reasoningEffort": "high" })), NATIVE_URL),
            Some(4096)
        );
        // 未知档位：与 medium 同档
        assert_eq!(
            resolve_thinking_budget(&provider(json!({ "reasoningEffort": "ultra" })), NATIVE_URL),
            Some(2048)
        );
        // 两者都没有：不下发
        assert_eq!(
            resolve_thinking_budget(&provider(json!({})), NATIVE_URL),
            None
        );
    }

    #[test]
    fn the_budget_leaves_room_for_the_answer_and_stays_legal() {
        // max_tokens=2048 只能给 1024，而不是 2047
        assert_eq!(
            resolve_thinking_budget(
                &provider(json!({ "maxTokens": 2048, "reasoningEffort": "high" })),
                NATIVE_URL
            ),
            Some(1024)
        );
        // 放不下合法预算 + 正文预留：整个 thinking 不下发
        assert_eq!(
            resolve_thinking_budget(
                &provider(json!({ "maxTokens": 1500, "reasoningEffort": "high" })),
                NATIVE_URL
            ),
            None
        );
        // 显式预算也要夹到上限内（4096 - 1024 预留）
        assert_eq!(
            resolve_thinking_budget(
                &provider(json!({ "maxTokens": 4096, "thinkingBudget": 999_999 })),
                NATIVE_URL
            ),
            Some(3072)
        );
    }

    #[test]
    fn a_non_native_endpoint_never_gets_a_thinking_budget() {
        let gateway = provider(json!({
            "baseUrl": "https://gw.example.com",
            "reasoningEffort": "high",
        }));
        assert_eq!(
            resolve_thinking_budget(&gateway, "https://gw.example.com"),
            None
        );
    }

    #[test]
    fn the_anchor_stays_on_the_last_real_user_message() {
        let messages = vec![
            json!({ "role": "user", "content": "一" }),
            json!({
                "role": "assistant",
                "content": null,
                "tool_calls": [{ "id": "c1", "type": "function", "function": { "name": "f", "arguments": "{}" } }],
            }),
            json!({ "role": "tool", "tool_call_id": "c1", "content": "结果" }),
        ];
        // 只留 anchor 断点：工具结果也变成 role=user，但 anchor 不能退化到它身上
        let anchor_only = CachePlan {
            breakpoints: vec![Breakpoint::Anchor],
            ..native_plan()
        };
        let (_, out) = to_anthropic_messages(&messages, &anchor_only, false);
        assert_eq!(
            out[0]["content"][0]["cache_control"],
            json!({ "type": "ephemeral" })
        );
        assert!(out[2]["content"][0].get("cache_control").is_none());
    }

    #[test]
    fn prefix_reuse_moves_both_the_anchor_and_the_tail_back_one_message() {
        let messages = vec![
            json!({ "role": "user", "content": "一" }),
            json!({ "role": "user", "content": "合成指令" }),
        ];
        let (_, out) = to_anthropic_messages(&messages, &native_plan(), true);
        // 末条是合成指令：anchor 回退到上一条真实 user，tail 也前移一条
        assert!(out[0]["content"][0].get("cache_control").is_some());
        assert!(out[1]["content"][0].get("cache_control").is_none());
    }

    #[test]
    fn parallel_tool_results_merge_into_one_user_message() {
        let messages = vec![
            json!({
                "role": "assistant",
                "content": null,
                "tool_calls": [
                    { "id": "c1", "type": "function", "function": { "name": "f", "arguments": "{}" } },
                    { "id": "c2", "type": "function", "function": { "name": "g", "arguments": "{}" } },
                ],
            }),
            json!({ "role": "tool", "tool_call_id": "c1", "content": "一" }),
            json!({ "role": "tool", "tool_call_id": "c2", "content": "二" }),
        ];
        let (_, out) = to_anthropic_messages(&messages, &native_plan(), false);
        assert_eq!(out.len(), 2);
        assert_eq!(out[1]["content"].as_array().unwrap().len(), 2);
        assert_eq!(out[1]["content"][1]["tool_use_id"], "c2");
    }

    #[test]
    fn a_real_user_message_is_never_absorbed_into_tool_results() {
        let messages = vec![
            json!({ "role": "user", "content": "先说一句" }),
            json!({ "role": "tool", "tool_call_id": "c1", "content": "结果" }),
        ];
        let (_, out) = to_anthropic_messages(&messages, &native_plan(), false);
        assert_eq!(out.len(), 2);
        assert_eq!(out[1]["content"][0]["type"], "tool_result");
    }

    #[test]
    fn history_thinking_blocks_are_dropped_unless_thinking_is_on() {
        let messages = vec![
            json!({
                "role": "assistant",
                "content": "答",
                "anthropic_thinking": [{ "type": "thinking", "thinking": "想", "signature": "sig" }],
            }),
            json!({ "role": "user", "content": "hi" }),
        ];
        let plan = native_plan();
        let with_effort = provider(json!({ "reasoningEffort": "high" }));
        let initial = DegradeState::initial(&with_effort, NATIVE_URL, false);
        let build = |use_thinking: bool| {
            build_request(&Request {
                provider: &with_effort,
                url: NATIVE_URL,
                messages: &messages,
                tools: &[],
                tool_choice: None,
                tool_cache_anchor: None,
                prefix_reuse: false,
                context_editing: None,
                plan: &plan,
                state: DegradeState {
                    use_thinking,
                    ..initial
                },
            })
        };
        let on = build(true);
        assert_eq!(on["messages"][0]["content"][0]["type"], "thinking");
        assert_eq!(on["thinking"]["budget_tokens"], 4096);
        // 关掉后：历史 thinking 块剥掉，thinking 参数也不发
        let off = build(false);
        assert_eq!(off["messages"][0]["content"][0]["type"], "text");
        assert!(off.get("thinking").is_none());
    }

    #[test]
    fn the_degraded_levels_strip_cache_control_everywhere() {
        let messages = vec![
            json!({ "role": "system", "content": "一" }),
            json!({ "role": "user", "content": "hi" }),
        ];
        let tools = vec![json!({
            "type": "function",
            "function": { "name": "f", "description": "说明", "parameters": {} },
        })];
        let plan = native_plan();
        let plain = provider(json!({}));
        let initial = DegradeState::initial(&plain, NATIVE_URL, false);
        let build = |cache_level| {
            build_request(&Request {
                provider: &plain,
                url: NATIVE_URL,
                messages: &messages,
                tools: &tools,
                tool_choice: None,
                tool_cache_anchor: None,
                prefix_reuse: false,
                context_editing: None,
                plan: &plan,
                state: DegradeState {
                    cache_level,
                    ..initial
                },
            })
        };

        let full = build(CacheLevel::Full);
        assert!(full["system"][0].get("cache_control").is_some());
        assert!(full["tools"][0].get("cache_control").is_some());

        // minimal：只留 system 首块 + 最后一条非空消息
        let minimal = build(CacheLevel::Minimal);
        assert!(minimal["system"][0].get("cache_control").is_some());
        assert!(
            minimal["messages"][0]["content"][0]
                .get("cache_control")
                .is_some()
        );
        assert!(minimal["tools"][0].get("cache_control").is_none());

        // off：整个字段都不发
        let off = build(CacheLevel::Off);
        assert!(off["system"][0].get("cache_control").is_none());
        assert!(
            off["messages"][0]["content"][0]
                .get("cache_control")
                .is_none()
        );
        assert!(off["tools"][0].get("cache_control").is_none());
    }

    #[test]
    fn a_one_shot_request_writes_no_breakpoints_at_all() {
        // 无工具、无 assistant/tool 轮、user ≤1：写入永远读不回来
        let messages = vec![json!({ "role": "user", "content": "hi" })];
        assert!(is_one_shot_request(&messages, &[]));
        let plan = without_cache_writes(&native_plan());
        let (_, out) = to_anthropic_messages(&messages, &plan, false);
        assert!(out[0]["content"][0].get("cache_control").is_none());
        // 带工具目录就不是一次性请求
        assert!(!is_one_shot_request(
            &messages,
            &[json!({ "function": { "name": "f" } })]
        ));
    }
}
