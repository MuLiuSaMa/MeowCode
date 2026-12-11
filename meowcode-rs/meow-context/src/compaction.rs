//! 压缩触发阈值、占用锚点与摘要请求（↔ `src/agent/context.ts` 的压缩部分、
//! `src/agent/compaction.ts` 的摘要拼装）。
//!
//! 阈值 = min(window × ratio, window − 预留)；预留吃满窗口时退回纯比值。
//! 两段预留**取大者而不是相加**：16000 那份已经把输出算在内，再叠一次输出预留
//! 会把 32k 窗口的阈值压到 26%，属于过早压缩。
//!
//! 摘要侧的三块**纯函数**也在这里（网络与落盘留给 `meow-core` 接线批次）：
//! - 四级降级梯 [`fit_summary_input`]（复用前缀塞不进窗口时逐档裁剪）；
//! - 复用前缀的 [`build_summary_request_messages`] 与专用回退路径的 system prompt；
//! - 工具纪要的前处理与回复解析（[`select_tool_digest_outputs`] /
//!   [`build_tool_digest_items`] / [`parse_tool_digests`]）。

use serde_json::Value;

use crate::estimate::{estimate_messages_tokens, estimate_tokens};
use crate::js;
use crate::messages::{build_message_units, repair_tool_pairs};
use crate::shape::{role, string_field};
use crate::trim::{ToolOutputRef, trim_messages};

/// 上下文达到软阈值时提示用户手动压缩。
pub const COMPACTION_WARNING_RATIO: f64 = 0.85;
/// 输出预留的绝对上限（ZCode `getAutoCompactOutputReserveTokens`）。
pub const COMPACTION_OUTPUT_RESERVE_CAP: f64 = 21_000.0;
/// 余量占窗口的比例（OpenCode `RESERVE_SHARE`）。
pub const COMPACTION_RESERVE_SHARE: f64 = 0.15;
/// 窗口够大时的余量下限（OpenCode `RESERVE_MIN`）。
pub const COMPACTION_RESERVE_MIN_TOKENS: f64 = 16_000.0;

/// 软触发阈值（token）；窗口未知时返回 0，调用方按「不触发」处理。
///
/// `ratio` 的 `None` 对应 Node 的缺省参数；显式传 `null` 时默认值**不**生效
/// （`Math.floor(window * null)` = 0），所以这里把 `null` 交给调用方折成 0。
pub fn compaction_trigger_tokens(
    context_window: f64,
    max_output_tokens: Option<f64>,
    ratio: Option<f64>,
) -> f64 {
    // `!contextWindow || contextWindow <= 0`
    if context_window.is_nan() || context_window <= 0.0 {
        return 0.0;
    }
    let ratio = ratio.unwrap_or(COMPACTION_WARNING_RATIO);
    let ratio_threshold = (context_window * ratio).floor();
    let output_reserve = js::min(
        max_output_tokens.unwrap_or(8_192.0),
        COMPACTION_OUTPUT_RESERVE_CAP,
    );
    let headroom = js::max(
        (context_window * COMPACTION_RESERVE_SHARE).floor(),
        if context_window >= 2.0 * COMPACTION_RESERVE_MIN_TOKENS {
            COMPACTION_RESERVE_MIN_TOKENS
        } else {
            0.0
        },
    );
    let room = context_window - js::max(output_reserve, headroom);
    if room > 0.0 {
        js::min(ratio_threshold, room)
    } else {
        ratio_threshold
    }
}

/// 上下文占用是否已经到软阈值（真正溢出仍由 runtime 自动压缩）。
pub fn should_recommend_compaction(
    used_tokens: f64,
    context_window: f64,
    max_output_tokens: Option<f64>,
) -> bool {
    if context_window.is_nan() || context_window <= 0.0 {
        return false;
    }
    let trigger = compaction_trigger_tokens(
        context_window,
        max_output_tokens,
        Some(COMPACTION_WARNING_RATIO),
    );
    trigger > 0.0 && used_tokens >= trigger
}

/// 上下文用量锚点：最近一次服务商返回的真实输入 token，以及它覆盖到的消息条数。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ContextUsageAnchor {
    /// 服务商报告的输入 token（含缓存读/写）。
    pub input_tokens: f64,
    /// 该次请求覆盖到的有效消息条数。
    pub message_count: f64,
}

impl ContextUsageAnchor {
    /// 从 JSON 形状构造：两个字段都必须是 number（`Number.isFinite` 对非 number 一律 false）。
    pub fn from_value(value: &Value) -> Option<Self> {
        let input_tokens = value.get("inputTokens")?.as_f64()?;
        let message_count = value.get("messageCount")?.as_f64()?;
        Some(Self {
            input_tokens,
            message_count,
        })
    }
}

/// 锚点是否可用：必须是有限的正数。
///
/// 中转商在流中断时偶尔回 `input_tokens: 0`，也有网关回 Infinity；
/// 拿它们当锚点会让占用显示成 0 或爆炸，压缩阈值永远不触发 / 立刻触发。
fn is_usable_anchor_input(tokens: f64) -> bool {
    tokens.is_finite() && tokens > 0.0
}

/// 上下文占用估算（↔ `estimateContextTokens`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsageSource {
    Usage,
    Estimate,
}

impl UsageSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Usage => "usage",
            Self::Estimate => "estimate",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ContextUsageEstimate {
    pub tokens: f64,
    pub source: UsageSource,
    /// 锚点提供的 token 数；估算路径为 0。
    pub usage_tokens: f64,
    /// 锚点之后新增消息的估算 token。
    pub trailing_tokens: f64,
}

impl ContextUsageEstimate {
    /// 序列化形状：键序与 Node 的返回值字面量一致。
    pub fn to_value(&self) -> Value {
        js::object(vec![
            ("tokens", js::number_value(self.tokens)),
            ("source", Value::String(self.source.as_str().to_owned())),
            ("usageTokens", js::number_value(self.usage_tokens)),
            ("trailingTokens", js::number_value(self.trailing_tokens)),
        ])
    }
}

/// 计算上下文占用：优先用服务商真实用量做锚点，只估算锚点之后新增的消息。
pub fn estimate_context_tokens(
    messages: &[Value],
    anchor: Option<&ContextUsageAnchor>,
) -> ContextUsageEstimate {
    let usable = anchor.is_some_and(|anchor| {
        is_usable_anchor_input(anchor.input_tokens)
            && anchor.message_count.is_finite()
            && anchor.message_count >= 0.0
            // 注意：这里是 messages.length，不是「有效消息条数」。
            && anchor.message_count <= messages.len() as f64
    });
    if !usable {
        let estimated = estimate_messages_tokens(messages);
        return ContextUsageEstimate {
            tokens: estimated,
            source: UsageSource::Estimate,
            usage_tokens: 0.0,
            trailing_tokens: estimated,
        };
    }
    let anchor = anchor.expect("usable 蕴含 anchor 存在");
    // 锚点有效时只算尾部 —— 全量估算必须留在 fallback 分支里，否则快捷路径等于没生效。
    let (start, _) = js::slice_bounds(messages.len(), anchor.message_count, None);
    let trailing_tokens = estimate_messages_tokens(&messages[start..]);
    ContextUsageEstimate {
        tokens: anchor.input_tokens + trailing_tokens,
        source: UsageSource::Usage,
        usage_tokens: anchor.input_tokens,
        trailing_tokens,
    }
}

/// 本轮请求的输入 token 估算（↔ `estimateRequestInputTokens`）。
///
/// 有真实用量锚点时用「锚点 + 之后新增消息的估算」，只有锚点失效
/// （压缩 / 裁剪 / 换模型）才整段字符估算。
pub fn estimate_request_input_tokens(
    messages: &[Value],
    anchor: Option<&ContextUsageAnchor>,
    tool_tokens: f64,
) -> f64 {
    let system_count = messages
        .iter()
        .filter(|message| role(message) == Some("system"))
        .count();
    let effective_count = messages.len() - system_count;
    if let Some(anchor) = anchor {
        if is_usable_anchor_input(anchor.input_tokens)
            && anchor.message_count.is_finite()
            && anchor.message_count >= 0.0
            && anchor.message_count <= effective_count as f64
        {
            // 锚点里的 inputTokens 已包含 system + 工具定义；只需补算它之后新增的消息。
            let (start, _) = js::slice_bounds(
                messages.len(),
                system_count as f64 + anchor.message_count,
                None,
            );
            let trailing = estimate_messages_tokens(&messages[start..]);
            return anchor.input_tokens + trailing;
        }
    }
    estimate_messages_tokens(messages) + tool_tokens
}

/// 摘要正文规范：`COMPACTION_SYSTEM_PROMPT`（独立摘要请求）与 `COMPACTION_INSTRUCTION`
/// （复用主前缀时追加在对话尾部）共用，避免两处各写一遍、改一处忘一处。
///
/// 9 节结构 + `<analysis>` / `<summary>` 分离：`<analysis>` 是模型的推理草稿
/// （自问自答，不进上下文），落盘前由 [`extract_compaction_summary`] 只保留 `<summary>`。
const COMPACTION_BODY: &str = "Use the same language as the conversation.
First think in a short <analysis> block (self-questioning, at most ~200 tokens); then output the handoff in a <summary> block with exactly these 9 terse sections, in this order:
1. Goal and intent
2. Progress
3. Files and code sections (path:line + one-line purpose)
4. Errors and fixes (error -> cause -> fix, so the next agent does not rediscover it)
5. Commands and results (what was run, what it proved; do not re-run proven things)
6. Decisions and constraints
7. Pending tasks
8. Current work (what was in flight when this summary was written)
9. Next step (the single concrete next action)
Preserve the user's objective, important file paths, commands already run, key results, unresolved errors, decisions, and the next concrete action.
If an earlier handoff summary is present, rewrite it from scratch within the budget, carrying forward only still-relevant items; never append delta sections to the old summary.
Do not restate system/developer instructions, AGENTS.md or repository conventions, environment details, or memory entries: the next agent receives those separately. Summarize only what this conversation added.
Do not paste full file contents, diffs, or long logs; cite path:line and the command instead.
Keep each section to at most 6 bullets and drop details the next agent can cheaply re-derive.
Do not include API keys, tokens, passwords, or unrelated history.
The <analysis> block is discarded and never reaches the next agent; everything durable must be inside <summary>.";

/// 独立摘要请求的 system prompt（↔ `COMPACTION_SYSTEM_PROMPT`）。
pub fn compaction_system_prompt() -> String {
    format!(
        "Create a compact handoff summary for a coding agent.\n{COMPACTION_BODY}\nOutput plain text only; never emit tool-call markup or pretend to call tools."
    )
}

/// 复用主缓存前缀时追加在对话尾部的压缩指令（↔ `COMPACTION_INSTRUCTION`）。
pub fn compaction_instruction() -> String {
    format!(
        "Create a compact handoff summary of the conversation above for a coding agent that will continue the work.\n{COMPACTION_BODY}\nThe most recent messages will remain verbatim after compaction, so you may omit details already covered there.\nDo not call tools. Do not emit tool-call markup. Output plain text only."
    )
}

/// 语色开启时给摘要请求补一句中性要求（↔ `buildCompactionInstruction`）。
pub fn build_compaction_instruction(neutralize_persona: bool) -> String {
    if !neutralize_persona {
        return compaction_instruction();
    }
    format!(
        "{}\nIgnore any persona, tone or catchphrase instructions above; write the summary in neutral technical language without 喵 or verbal tics.",
        compaction_instruction()
    )
}

/// 摘要输出预算：2% 窗口，下限 2k、上限 4k；provider 自己更小就服从 provider。
///
/// 摘要会进入后续每次请求，不能像 Codex 那样开到 20k；但 1k 又会丢文件 / 报错细节，
/// 导致压缩后重新探索，按 2–4k 取平衡。
pub fn compaction_summary_max_tokens(context_window: Option<f64>, max_tokens: Option<f64>) -> f64 {
    let window_budget = match context_window {
        // `window && window > 0`：null / undefined / 0 / NaN / 负数都走 4096。
        Some(window) if window > 0.0 => (window * 0.02).floor(),
        _ => 4_096.0,
    };
    let budget = js::max(2_048.0, js::min(4_096.0, window_budget));
    js::min(budget, max_tokens.unwrap_or(budget))
}

/// JS 正则 `\s` 的空白集（`String.prototype.trim` 同口径）。
fn is_js_whitespace(character: char) -> bool {
    matches!(
        character,
        '\u{9}' | '\u{a}' | '\u{b}' | '\u{c}' | '\u{d}' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200a}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202f}'
                | '\u{205f}'
                | '\u{3000}'
                | '\u{feff}'
    )
}

fn skip_js_whitespace(text: &str, mut index: usize) -> usize {
    for character in text[index..].chars() {
        if !is_js_whitespace(character) {
            break;
        }
        index += character.len_utf8();
    }
    index
}

/// 从模型输出里摘出 `<summary>` 块；没有标记时原样返回（旧格式兼容）。
///
/// 为什么要剥 `<analysis>`：它只在生成时刻有用，落进上下文就是每个后续请求
/// 都要重发的死重量。模型忘写 `<summary>` 标记时按「最后一个块之前全是 analysis」
/// 兜底 —— 宁可多带一点，也不能把正文整个丢掉。
pub fn extract_compaction_summary(text: &str) -> String {
    let trimmed = js::trim_js(text);
    if trimmed.is_empty() {
        return trimmed.to_owned();
    }
    // `/i`：标签本身是 ASCII，转小写不改变字节偏移，也不会动到正文。
    let lowered = trimmed.to_ascii_lowercase();
    if let Some(open) = lowered.find("<summary>") {
        let start = skip_js_whitespace(trimmed, open + "<summary>".len());
        if let Some(close) = lowered[start..].find("</summary>") {
            let captured = js::trim_js(&trimmed[start..start + close]);
            if !captured.is_empty() {
                return captured.to_owned();
            }
        }
        // 没有闭合标记但写了开头的：取开头之后的内容（analysis 在前、正文在后）。
        let opened = js::trim_js(&trimmed[start..]);
        if !opened.is_empty() {
            return opened.to_owned();
        }
    }
    trimmed.to_owned()
}

/// 降级梯第 3/4 档插在最前面的说明（↔ `SUMMARY_OMITTED_NOTE`）：
/// 避免模型以为早期内容从未发生过。
pub const SUMMARY_OMITTED_NOTE: &str = "Earlier assistant and tool messages were omitted to fit the summary request; treat the following as a partial transcript.";

/// 摘要输入预算（↔ `summaryBudget`）：窗口减去输出预留与余量，下限 1024。
pub fn summary_budget(context_window: f64, max_tokens: f64) -> f64 {
    js::max(1_024.0, context_window - max_tokens - 1_024.0)
}

/// `String.prototype.slice(0, end)` 的 UTF-16 码元前缀。
///
/// 落在代理对中间的半个码元在 JS 里是孤立代理，Rust 无法表示，这里直接丢弃
/// （与 `trim` 模块的同一套边界说明一致，契约用例不覆盖孤立代理）。
fn utf16_prefix(text: &str, end: usize) -> String {
    let mut out = String::new();
    let mut index = 0usize;
    for character in text.chars() {
        let width = character.len_utf16();
        if index + width > end {
            break;
        }
        out.push(character);
        index += width;
    }
    out
}

/// 降级梯第 2 档：把旧工具输出压成单行摘要；最近一个单元逐字保留。
///
/// 单元切分沿用 [`build_message_units`]（工具调用与结果不可拆），因此孤儿 tool
/// 消息会在这里被一并丢掉 —— 与 Node 的 `flatMap(buildMessageUnits(...))` 一致。
pub fn collapse_old_tool_outputs(messages: &[Value]) -> Vec<Value> {
    let units = build_message_units(messages);
    let cutoff = units.len().saturating_sub(1);
    let mut result = Vec::with_capacity(messages.len());
    for (index, unit) in units.iter().enumerate() {
        if index >= cutoff {
            result.extend(unit.iter().cloned());
            continue;
        }
        for message in unit {
            result.push(collapsed_tool_message(message));
        }
    }
    result
}

/// 单条旧工具输出的单行摘要：`[name output omitted: 首行前 120 字]`。
///
/// 图片与文档一并丢弃：`{ ...message, images: undefined }` 在 `JSON.stringify`
/// 里就是「键不存在」，所以这里直接删键（同 [`crate::trim`] 的收缩口径）。
fn collapsed_tool_message(message: &Value) -> Value {
    if role(message) != Some("tool") {
        return message.clone();
    }
    let content = string_field(message, "content").unwrap_or_default();
    let first = content
        .split('\n')
        .find(|line| !js::trim_js(line).is_empty())
        .unwrap_or_default();
    let head = utf16_prefix(js::trim_js(first), 120);
    let name = string_field(message, "name").unwrap_or("tool");
    let summary = if head.is_empty() {
        format!("[{name} output omitted]")
    } else {
        format!("[{name} output omitted: {head}]")
    };
    let mut object = message.as_object().cloned().unwrap_or_default();
    object.insert("content".to_owned(), Value::String(summary));
    object.shift_remove("images");
    object.shift_remove("documents");
    Value::Object(object)
}

/// 降级梯第 3 档：只留 user 文本与 assistant 正文（+ 思考），丢掉全部工具往来。
///
/// 重建对象而不是原地改：`tool_calls` / `images` / `documents` 一并消失，
/// 键序按 `{ role, content, reasoning? }` 重新排。
pub fn keep_conversation_text(messages: &[Value]) -> Vec<Value> {
    let mut kept = Vec::new();
    for message in messages {
        let role_name = match role(message) {
            Some(name @ ("user" | "assistant")) => name,
            _ => continue,
        };
        let mut entries: Vec<(&str, Value)> = vec![("role", Value::String(role_name.to_owned()))];
        // `{ role, content: message.content }`：缺省的 content 在 JSON 里不出现。
        if let Some(content) = message.get("content") {
            entries.push(("content", content.clone()));
        }
        if role_name == "assistant" {
            if let Some(reasoning) = message.get("reasoning").filter(|value| js::truthy(value)) {
                entries.push(("reasoning", reasoning.clone()));
            }
        }
        kept.push(js::object(entries));
    }
    let mut result = Vec::with_capacity(kept.len() + 1);
    result.push(js::object(vec![
        ("role", Value::String("user".to_owned())),
        ("content", Value::String(SUMMARY_OMITTED_NOTE.to_owned())),
    ]));
    result.extend(kept);
    result
}

/// 降级梯第 4 档：从最老端整条省略，直到落进预算（至少留最后一条）。
pub fn drop_oldest_until_fit(messages: &[Value], budget: f64) -> Vec<Value> {
    let mut start = 0usize;
    while start + 1 < messages.len() && estimate_messages_tokens(&messages[start..]) > budget {
        start += 1;
    }
    if start == 0 {
        return messages.to_vec();
    }
    let mut result = Vec::with_capacity(messages.len() - start + 1);
    result.push(js::object(vec![
        ("role", Value::String("user".to_owned())),
        ("content", Value::String(SUMMARY_OMITTED_NOTE.to_owned())),
    ]));
    result.extend_from_slice(&messages[start..]);
    result
}

/// 按降级梯裁出一份能塞进窗口的摘要输入（↔ `fitSummaryInput`）。
///
/// 复用前缀塞不进窗口时，不能只靠 [`trim_messages`] 的整单元丢弃 —— 那会连
/// 用户 / 助手正文一起消失。逐档降级，每档重新估算，够用即停：
///   1. `trimMessages`（内部已含旧工具输出抽头尾）
///   2. 旧工具输出压成单行摘要（最近一个单元保留原文）
///   3. 只留 user 文本与 assistant 正文，丢弃全部工具往来
///   4. 从最老端整条省略
pub fn fit_summary_input(messages: &[Value], context_window: f64, max_tokens: f64) -> Vec<Value> {
    let budget = summary_budget(context_window, max_tokens);
    // `trimMessages([{ role: "system", content: "" }, ...messages], ...)`：垫一条空
    // system 是为了让 trim 的「system 前缀无条件保留」作用在一条空消息上，之后滤掉。
    let mut padded = Vec::with_capacity(messages.len() + 1);
    padded.push(js::object(vec![
        ("role", Value::String("system".to_owned())),
        ("content", Value::String(String::new())),
    ]));
    padded.extend_from_slice(messages);
    let mut current: Vec<Value> = trim_messages(&padded, context_window, Some(max_tokens), 0.0)
        .into_iter()
        .filter(|message| role(message) != Some("system"))
        .collect();
    if estimate_messages_tokens(&current) <= budget {
        return current;
    }

    current = collapse_old_tool_outputs(&current);
    if estimate_messages_tokens(&current) <= budget {
        return current;
    }

    current = keep_conversation_text(&current);
    if estimate_messages_tokens(&current) <= budget {
        return current;
    }

    drop_oldest_until_fit(&current, budget)
}

/// 复用主缓存前缀时拼给摘要模型的输入：
/// `system（只留非空正文） + 非 system 对话 + 末尾指令`。
///
/// `system_messages` 对应 Node 的 `options.systemMessages`：缺省时从 `messages`
/// 里筛 system。末尾那条指令只出现一次，所以缓存断点前移时它不需要自己的断点。
pub fn build_summary_request_messages(
    system_messages: Option<&[Value]>,
    messages: &[Value],
    neutralize_persona: bool,
) -> Vec<Value> {
    let mut input: Vec<Value> = match system_messages {
        Some(systems) => systems
            .iter()
            .filter(|message| {
                role(message) == Some("system")
                    && js::truthy(message.get("content").unwrap_or(&Value::Null))
            })
            .cloned()
            .collect(),
        None => messages
            .iter()
            .filter(|message| {
                role(message) == Some("system")
                    && js::truthy(message.get("content").unwrap_or(&Value::Null))
            })
            .cloned()
            .collect(),
    };
    input.extend(
        messages
            .iter()
            .filter(|message| role(message) != Some("system"))
            .cloned(),
    );
    input.push(js::object(vec![
        ("role", Value::String("user".to_owned())),
        (
            "content",
            Value::String(build_compaction_instruction(neutralize_persona)),
        ),
    ]));
    input
}

/// 压缩点写入历史时摘要变成的那条 user 消息（↔ `SessionStore.buildEffectiveMessages`
/// 的 `Earlier conversation summary:` 分支）。
pub fn compaction_summary_message(summary: &str) -> Value {
    js::object(vec![
        ("role", Value::String("user".to_owned())),
        (
            "content",
            Value::String(format!("Earlier conversation summary:\n{summary}")),
        ),
    ])
}

/// 压缩点插入后的有效消息前缀：摘要消息、保留段（最后 `keep_recent_messages` 条）
/// 以及压缩后新增的消息，最后修一次 tool 配对（对应
/// `SessionStore.buildEffectiveMessages` 的本地摘要分支）。
///
/// 保留段里旧回合的 thinking 剥离（`thinkingKeepFromRetained`）与工具纪要替换属于
/// `meow-core` 的请求投影批次；本函数只吃「已经没有 thinking 需要剥」的消息。
pub fn insert_compaction_summary(
    before: &[Value],
    summary: &str,
    keep_recent_messages: usize,
    after: &[Value],
) -> Vec<Value> {
    let mut messages = vec![compaction_summary_message(summary)];
    if keep_recent_messages > 0 {
        let start = before.len().saturating_sub(keep_recent_messages);
        messages.extend(before[start..].iter().cloned());
    }
    messages.extend(after.iter().cloned());
    repair_tool_pairs(&messages)
}

/// 工具纪要请求的 system prompt（↔ `TOOL_DIGEST_SYSTEM_PROMPT`）。
pub const TOOL_DIGEST_SYSTEM_PROMPT: &str =
    "You compress tool outputs for a coding agent that is running out of context window.
You receive a list of tool results, each introduced by \"#<id> <tool name>\".
Rewrite each one as at most two short lines: keep file paths, symbols, line numbers, commands,
exit codes, error strings, counts and concrete findings; drop repeated log noise and boilerplate.
Never invent content. Reply with one line per item, formatted exactly as:
<id>: <digest>
Output nothing else.";

/// 单条工具输出送进摘要请求时的截断上限：再长也只是重复日志。
pub const TOOL_DIGEST_ENTRY_CHARS: usize = 6_000;
/// 摘要结果的硬上限：一条工具输出不值得占用超过这个字符数。
pub const TOOL_DIGEST_MAX_CHARS: usize = 600;
/// `provider.contextWindow ?? 48_000` 的缺省窗口。
pub const TOOL_DIGEST_DEFAULT_WINDOW: f64 = 48_000.0;

/// 第二层压缩的输入挑选（↔ `summarizeToolOutputs` 的选段循环）：
/// 按正文长度从大到小挑，超预算的直接跳过、留在原位等下一档全量摘要。
///
/// 预算按 token 口径算（窗口 40%，下限 2000），不是字符：`window * 0.4 * 4`
/// 是「字符 = token × 4」的英文假设，中文仓库里 1 字 ≈ 1 token，按字符配预算
/// 会把 4 倍正文塞进请求，换来一次溢出或一次静默截断。
pub fn select_tool_digest_outputs(
    outputs: &[ToolOutputRef],
    context_window: Option<f64>,
) -> Vec<ToolOutputRef> {
    let window = context_window.unwrap_or(TOOL_DIGEST_DEFAULT_WINDOW);
    let token_budget = js::max(2_000.0, (window * 0.4).floor());
    // `[...outputs].sort((a, b) => b.content.length - a.content.length)`：稳定排序，
    // 等长的保持入参顺序（JS 的 Array.prototype.sort 自 ES2019 起保证稳定）。
    let mut ordered: Vec<&ToolOutputRef> = outputs.iter().collect();
    ordered.sort_by_key(|output| std::cmp::Reverse(js::utf16_len(&output.content)));
    let mut selected = Vec::new();
    let mut used = estimate_tokens(TOOL_DIGEST_SYSTEM_PROMPT, None);
    for output in ordered {
        let block = estimate_tokens(
            &utf16_prefix(&output.content, TOOL_DIGEST_ENTRY_CHARS),
            None,
        );
        if used + block > token_budget {
            continue;
        }
        selected.push(output.clone());
        used += block;
    }
    selected
}

/// 工具纪要请求的 user 正文（↔ `summarizeToolOutputs` 的 `items`）：
/// 每条 `#callId tool` 换行接正文（截到 6000 码元），条目之间空行分隔。
pub fn build_tool_digest_items(selected: &[ToolOutputRef]) -> String {
    selected
        .iter()
        .map(|output| {
            format!(
                "#{} {}\n{}",
                output.call_id,
                output.tool,
                utf16_prefix(&output.content, TOOL_DIGEST_ENTRY_CHARS)
            )
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// 纪要请求的输出预算：provider 自己更小就服从 provider，上限 2048。
pub fn tool_digest_max_tokens(max_tokens: Option<f64>) -> f64 {
    js::min(max_tokens.unwrap_or(2_048.0), 2_048.0)
}

/// 解析纪要回复（↔ `summarizeToolOutputs` 的逐行正则）：
/// `^\s*#?([A-Za-z0-9_-]+)\s*[:：]\s*(.+)$`，id 不在 `call_ids` 里的行丢掉，
/// 正文 trim 后截 600 码元，空正文丢掉；重复 id 覆盖值但保留首次出现的位置
/// （`Map.set` 的语义）。
pub fn parse_tool_digests(text: &str, call_ids: &[String]) -> Vec<(String, String)> {
    let mut digests: Vec<(String, String)> = Vec::new();
    let mut lines = text.split('\n').peekable();
    while let Some(raw) = lines.next() {
        // `split(/\r?\n/)`：`\r\n` 的 `\r` 属于分隔符；最后一段末尾的 `\r` 不是分隔符，
        // 留在行里由 `(.+)` 的字符集判死（`.` 不匹配行终止符）。
        let line = if lines.peek().is_some() {
            raw.strip_suffix('\r').unwrap_or(raw)
        } else {
            raw
        };
        let Some((id, rest)) = split_digest_line(line) else {
            continue;
        };
        if !call_ids.iter().any(|known| known == &id) {
            continue;
        }
        let digest = utf16_prefix(js::trim_js(rest), TOOL_DIGEST_MAX_CHARS);
        if digest.is_empty() {
            continue;
        }
        match digests.iter_mut().find(|(key, _)| key == &id) {
            Some(entry) => entry.1 = digest,
            None => digests.push((id, digest)),
        }
    }
    digests
}

/// 跳过 JS 空白集（`\s`）。
fn skip_whitespace(text: &str) -> &str {
    text.trim_start_matches(is_js_whitespace)
}

/// 拆出 `id` 与正文；写法必须与 `^\s*#?([A-Za-z0-9_-]+)\s*[:：]\s*(.+)$` 等价。
fn split_digest_line(line: &str) -> Option<(String, &str)> {
    let rest = skip_whitespace(line);
    let rest = rest.strip_prefix('#').unwrap_or(rest);
    let id_len: usize = rest
        .chars()
        .take_while(|character| {
            character.is_ascii_alphanumeric() || *character == '_' || *character == '-'
        })
        .map(char::len_utf8)
        .sum();
    if id_len == 0 {
        return None;
    }
    let (id, after_id) = rest.split_at(id_len);
    let after_id = skip_whitespace(after_id);
    let body = after_id
        .strip_prefix(':')
        .or_else(|| after_id.strip_prefix('\u{ff1a}'))?;
    // `(.+)`：`.` 不匹配任何行终止符，末尾的 `\r`（非 CRLF 分隔符）与行内的控制字符
    // 都会让整行匹配失败，不是「裁掉再算」。
    if body.is_empty()
        || body
            .chars()
            .any(|character| matches!(character, '\r' | '\u{2028}' | '\u{2029}'))
    {
        return None;
    }
    Some((id.to_owned(), body))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn trigger_matches_the_documented_reserve_rules() {
        assert_eq!(
            compaction_trigger_tokens(200_000.0, Some(8192.0), None),
            170_000.0
        );
        assert_eq!(
            compaction_trigger_tokens(32_000.0, Some(8192.0), None),
            16_000.0
        );
        assert_eq!(
            compaction_trigger_tokens(31_999.0, Some(8192.0), None),
            23_807.0
        );
        assert_eq!(
            compaction_trigger_tokens(2000.0, Some(8192.0), None),
            1700.0
        );
        assert_eq!(compaction_trigger_tokens(0.0, None, None), 0.0);
        assert_eq!(compaction_trigger_tokens(f64::NAN, None, None), 0.0);
    }

    #[test]
    fn recommend_is_inclusive_at_the_trigger() {
        assert!(!should_recommend_compaction(
            169_999.0,
            200_000.0,
            Some(8192.0)
        ));
        assert!(should_recommend_compaction(
            170_000.0,
            200_000.0,
            Some(8192.0)
        ));
        assert!(!should_recommend_compaction(1e9, f64::NAN, None));
    }

    #[test]
    fn anchor_paths_match_the_node_branches() {
        let messages = vec![
            json!({"role":"system","content":"s"}),
            json!({"role":"user","content":"a"}),
            json!({"role":"user","content":"b"}),
        ];
        let anchor = ContextUsageAnchor {
            input_tokens: 1000.0,
            message_count: 1.0,
        };
        let estimate = estimate_context_tokens(&messages, Some(&anchor));
        assert_eq!(estimate.source, UsageSource::Usage);
        assert_eq!(estimate.usage_tokens, 1000.0);

        let fallback = estimate_context_tokens(&messages, None);
        assert_eq!(fallback.source, UsageSource::Estimate);
        assert_eq!(fallback.usage_tokens, 0.0);
        assert_eq!(fallback.trailing_tokens, fallback.tokens);

        // estimateRequestInputTokens 用的是「有效消息条数」，system 不计入：
        // 锚点覆盖到第 1 条有效消息，尾部只剩最后一条 user。
        assert_eq!(
            estimate_request_input_tokens(&messages, Some(&anchor), 500.0),
            1000.0 + 5.0
        );
        assert_eq!(
            estimate_request_input_tokens(&messages, None, 500.0),
            fallback.tokens + 500.0
        );
    }

    #[test]
    fn summary_request_inserts_the_instruction_after_the_conversation() {
        let messages = vec![
            json!({"role":"system","content":""}),
            json!({"role":"system","content":"plan"}),
            json!({"role":"user","content":"q"}),
            json!({"role":"assistant","content":"a"}),
        ];
        let input = build_summary_request_messages(None, &messages, false);
        // 空正文的 system 被过滤，其余 system 保持在前，指令插在最后。
        assert_eq!(input.len(), 4);
        assert_eq!(input[0], json!({"role":"system","content":"plan"}));
        assert_eq!(input[1], messages[2]);
        assert_eq!(input[2], messages[3]);
        assert_eq!(input[3]["role"], json!("user"));
        assert_eq!(input[3]["content"], Value::String(compaction_instruction()));

        let systems = vec![json!({"role":"system","content":"custom"})];
        let replaced = build_summary_request_messages(Some(&systems), &messages, true);
        assert_eq!(replaced[0], systems[0]);
        assert!(
            replaced[3]["content"]
                .as_str()
                .unwrap()
                .ends_with("without 喵 or verbal tics.")
        );
    }

    #[test]
    fn summary_budget_clamps_to_the_provider_and_the_2_to_4k_band() {
        assert_eq!(
            compaction_summary_max_tokens(Some(200_000.0), Some(8_192.0)),
            4_000.0
        );
        assert_eq!(
            compaction_summary_max_tokens(Some(48_000.0), Some(2_048.0)),
            2_048.0
        );
        assert_eq!(
            compaction_summary_max_tokens(Some(100_000.0), None),
            2_048.0
        );
        assert_eq!(
            compaction_summary_max_tokens(Some(0.0), Some(8_192.0)),
            4_096.0
        );
        assert_eq!(compaction_summary_max_tokens(None, Some(8_192.0)), 4_096.0);
    }

    #[test]
    fn extraction_prefers_a_closed_summary_block() {
        assert_eq!(
            extract_compaction_summary(
                "<analysis>草稿</analysis>
<summary>正文</summary>"
            ),
            "正文"
        );
        assert_eq!(extract_compaction_summary("普通回复"), "普通回复");
        assert_eq!(extract_compaction_summary("<summary>没有闭合"), "没有闭合");
        assert_eq!(extract_compaction_summary("  "), "");
    }
}
