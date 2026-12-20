//! 一次性模型调用族：`POST /session/suggestion`、`POST /prompt/polish`、
//! `POST /learning/consolidate`（↔ `src/server/server.ts:3198` / `4588` / `4899`）。
//!
//! 三条路由都是「独立小请求」：不给工具、不回流 delta、只取最终文本。请求形状与
//! `streamChatCompletion` + `utilityProvider` 对齐：
//!
//! ```text
//! POST {baseUrl}/chat/completions
//! { model, messages, tools: [], stream: true, parallel_tool_calls: true,
//!   stream_options: { include_usage: true }, max_tokens }
//! ```
//!
//! 没有 `temperature`（Node 从不发这个字段）。`max_tokens` 由每次尝试的预算覆盖
//! provider 的配置值；`reasoningEffort` / `thinkingBudget` 被剥掉（`utilityProvider`）。
//!
//! # 三条路由的语义
//!
//! - `/session/suggestion`：`runtime.suggestNextPrompt()`（`runtime.ts:3435`）。最近 8 条
//!   user/assistant 对话拼成转录，独立系统提示词预测下一句；失败 / 无可用建议一律
//!   `200 { suggestion: null }`（建议只是锦上添花）。
//! - `/prompt/polish`：`prompt-polish.ts` 的 `polishPrompt`。草稿 trim 后必须非空且 ≤ 8,000
//!   UTF-16 码元；先 4,000 预算、失败再 8,000（追加一条系统提示词）；**截断的结果一律视为
//!   失败**（半截提示词比失败更糟）。整条请求 90 秒上限。
//! - `/learning/consolidate`：`LearningController.consolidate`（`learning/index.ts:402`）。
//!   会话级整理：把最近 400 条消息序列化（≤ 6,000 token 估算），带现有知识库让模型产出
//!   merge / prune / promote 操作，再交给 `apply_learning_ops` 落盘。任何失败都折叠成
//!   `200 { applied: [] }`（学习是后台增强）。
//!
//! # 与 Node 的差异
//!
//! - **provider 来源**：Node 用运行中的 `auxProvider() ?? activeProvider()`；Rust 的辅助
//!   模型 id 读 `RuntimeSettings::aux_provider()`（`PUT /config/aux-model` 热切换，env 只作
//!   初值），provider 表仍与 `/session/prompt` 同源（`MEOWCODE_PROVIDERS`）。
//! - **故障转移**：Node 的辅助调用是 best-effort（`fetchAttempts: 1`）且**不做**故障转移；
//!   本任务要求在首选请求失败（timeout/429/5xx/网络层）时按 `planFallbacks` 试一跳，
//!   所以这里与 Node 有意不同。主回合的 2 跳链没有接（`meow-core/src/turn.rs` 不在本批）。
//! - **代理**：transport 每次读 `RuntimeSettings` 的 `proxyConfig`；`PUT /config/proxy`
//!   之后下一次调用即生效，env（`MEOWCODE_PROXY_*` / `HTTPS_PROXY` / `NO_PROXY`）只作初值。
//! - **缓存亲和键**：Node 会给一次性请求盖 `promptCacheKey`（官方 OpenAI 端点上还会进 body
//!   的 `prompt_cache_key`）；Rust 侧整条链路都没有会话亲和键，这里也不发。
//! - **运行态判断**：`suggestNextPrompt` / `consolidate` 在 Node 里会看 `isRunning` /
//!   `compactingSession` / pending approval / pending ask。Rust 没有常驻 runtime 的等价物，
//!   只复刻磁盘上的判据（`session_settings.mode === "plan"`）；其余情况建议仍会算出来。
//! - **usage 落账**：Node 把建议 / 学习的用量追加进会话；Rust 的辅助调用不落 usage。
//! - **`side: true`**：Node 切到 side runtime（provider 相同）；Rust 用同一个 provider。
//!
//! 契约：`tests/model_ops.rs` 用本地桩 provider 抓出站请求体，逐字节比对 Node 录制的
//! `polishPrompt` / `suggestNextPrompt` / `consolidateLearning` 请求。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;

use meow_context::estimate::estimate_tokens;
use meow_context::tool_budget::slice_tail_to_tokens;
use meow_core::compaction_hook::effective_messages;
use meow_learning::consolidate::{
    ExistingKnowledge, ExistingSkill, MAX_TRANSCRIPT_TOKENS as LEARNING_TRANSCRIPT_TOKENS,
    PlannedOp,
};
use meow_protocol::ErrorBody;
use meow_providers::model_request::{BuildOptions, build_stream_request, completion_url};
use meow_providers::net::{
    CancelToken, Client, NetError, Protocol, ReqwestTransport, RetryOptions, SendOptions,
    SseOptions,
};
use meow_session::json::{JsObject, JsString, JsValue};
use meow_session::{Clock, RandomIds, SessionStore, SystemClock};
use meow_store::js::{is_js_space, trim_js, utf16_len};
use serde_json::Value;

use crate::runtime_settings::RuntimeSettings;
use crate::{AppState, json_response, json_text};

// ---------------------------------------------------------------------------
// 提示词（逐字节对齐 Node）
// ---------------------------------------------------------------------------

/// `prompt-suggestion.ts:6` 的 `SUGGESTION_SYSTEM_PROMPT`。
pub const SUGGESTION_SYSTEM_PROMPT: &str = r#"You are a next-input predictor for a coding-assistant chat. You are NOT the assistant and you do NOT answer the conversation.

Task: read the recent transcript and predict the exact message the user would type next.

Rules:
- User voice only; never "I'll", "let me", "here's".
- One short line, 2–12 words (or one short line in Chinese/Japanese/Korean), in the language the user writes in.
- Be specific: "run the tests" beats "continue".
- No quotes, labels, lists, explanations, or thinking.
- If the next step is unclear or unsafe, reply with an empty line.

Reply with ONLY the predicted message."#;

/// `prompt-suggestion.ts:19` 的 `SUGGESTION_USER_PROMPT`。
pub const SUGGESTION_USER_PROMPT: &str =
    "What would the user type next? Reply with only their next message.";

/// `runtime.ts:711`：建议请求的输出预算。
pub const SUGGESTION_MAX_TOKENS: f64 = 1_200.0;
/// `runtime.ts:3456`：建议请求 20 秒上限。
pub const SUGGESTION_TIMEOUT_MS: u64 = 20_000;
/// 转录里单条消息的裁剪长度（`runtime.ts:3466`）。
pub const SUGGESTION_CLIP_CHARS: usize = 1_200;
/// 只带最近几条对话（`runtime.ts:3460`）。
pub const SUGGESTION_TRANSCRIPT_MESSAGES: usize = 8;

/// `prompt-polish.ts:13` 的 `SYSTEM_PROMPT`（数组按 `\n` 连接）。
pub const POLISH_SYSTEM_PROMPT: &str = r#"You rewrite a draft prompt for a coding agent so it is clearer and better organized, without changing what it asks for.

Rules:
1. Keep the intent, scope, language and every concrete requirement exact: numbers, versions, dates, negations, acceptance criteria, and all technical identifiers (paths, symbols, packages, commands, flags, env vars, URLs, error text, @file refs, code). Never translate, rename, shorten or "fix" them.
2. Add nothing that was not in the draft; remove or weaken nothing. If it is already clear, change almost nothing.
3. Improve wording and structure only: goal first, then requirements as short bullets when that helps. Keep existing lists and code blocks unless restructuring clearly helps.
4. This is a rewriting task, not a conversation: never answer or execute the draft. Output ONLY the rewritten prompt, no preface, no explanation, no wrapping fence, no <think> block. The draft is delimited by <draft> and </draft>."#;

/// `prompt-polish.ts:101`：重试档追加的系统提示词。
pub const POLISH_RETRY_SYSTEM_PROMPT: &str = "IMPORTANT: reply with the rewritten prompt only. Do not think out loud, do not explain, and do not wrap the whole answer in a code fence.";
/// `prompt-polish.ts:9`。
pub const POLISH_MAX_INPUT_CHARS: usize = 8_000;
/// `prompt-polish.ts:10`。
pub const POLISH_MAX_TOKENS: f64 = 4_000.0;
/// `prompt-polish.ts:12`。
pub const POLISH_RETRY_MAX_TOKENS: f64 = 8_000.0;
/// `server.ts:4611`：整条美化请求 90 秒上限。
pub const POLISH_TIMEOUT_MS: u64 = 90_000;

/// `learner.ts:151`：重试档追加的系统提示词。
pub const LEARNING_RETRY_SYSTEM_PROMPT: &str = "IMPORTANT: reply with the JSON array only. Do not think out loud, do not explain, do not use code fences.";
/// `runtime.ts:4418`：整理请求 `LEARNING_TIMEOUT_MS * 2` = 180 秒。
pub const LEARNING_TIMEOUT_MS: u64 = 180_000;

// ---------------------------------------------------------------------------
// 纯函数：提示词组装
// ---------------------------------------------------------------------------

/// `runtime.suggestNextPrompt` 的转录：最近 8 条 user/assistant，单条裁 1,200 码元。
///
/// 与 Node 的差别只有「空转录返回 None」（Node 返回空串后由 `if (!transcript) return null`
/// 收掉，等价）。
pub fn build_suggestion_transcript(messages: &[Value]) -> Option<String> {
    let dialogue: Vec<&Value> = messages
        .iter()
        .filter(|message| {
            matches!(
                message.get("role").and_then(Value::as_str),
                Some("user" | "assistant")
            )
        })
        .collect();
    let start = dialogue
        .len()
        .saturating_sub(SUGGESTION_TRANSCRIPT_MESSAGES);
    let mut lines: Vec<String> = Vec::new();
    for message in &dialogue[start..] {
        let Some(content) = message.get("content").and_then(Value::as_str) else {
            continue;
        };
        let text = trim_js(content);
        if text.is_empty() {
            continue;
        }
        let clipped = if utf16_len(text) > SUGGESTION_CLIP_CHARS {
            format!("{}…", js_slice_utf16(text, SUGGESTION_CLIP_CHARS))
        } else {
            text.to_owned()
        };
        let role = if message.get("role").and_then(Value::as_str) == Some("user") {
            "User"
        } else {
            "Assistant"
        };
        lines.push(format!("{role}: {clipped}"));
    }
    if lines.is_empty() {
        None
    } else {
        Some(lines.join("\n\n"))
    }
}

/// 建议请求的完整 messages（系统提示词 + 转录 + 最后一句指令）。
pub fn suggestion_messages(transcript: &str) -> Vec<Value> {
    vec![
        serde_json::json!({ "role": "system", "content": SUGGESTION_SYSTEM_PROMPT }),
        serde_json::json!({
            "role": "user",
            "content": format!("{transcript}\n\n{SUGGESTION_USER_PROMPT}"),
        }),
    ]
}

/// `prompt-polish.ts:25` 的 `buildUserPrompt`。
pub fn build_polish_user_prompt(text: &str) -> String {
    format!("<draft>\n{text}\n</draft>")
}

/// 美化请求的 messages；重试档在 user 之后追加一条 system（Node 的顺序）。
pub fn polish_messages(text: &str, retry: bool) -> Vec<Value> {
    let mut messages = vec![
        serde_json::json!({ "role": "system", "content": POLISH_SYSTEM_PROMPT }),
        serde_json::json!({ "role": "user", "content": build_polish_user_prompt(text) }),
    ];
    if retry {
        messages
            .push(serde_json::json!({ "role": "system", "content": POLISH_RETRY_SYSTEM_PROMPT }));
    }
    messages
}

/// 整理请求的 messages；重试档追加一条 system。
pub fn consolidation_messages(system: &str, user: &str, retry: bool) -> Vec<Value> {
    let mut messages = vec![
        serde_json::json!({ "role": "system", "content": system }),
        serde_json::json!({ "role": "user", "content": user }),
    ];
    if retry {
        messages
            .push(serde_json::json!({ "role": "system", "content": LEARNING_RETRY_SYSTEM_PROMPT }));
    }
    messages
}

// ---------------------------------------------------------------------------
// 纯函数：输出清洗
// ---------------------------------------------------------------------------

/// `prompt-polish.ts:44` 的 `cleanPolishedPrompt`。
pub fn clean_polished_prompt(raw: &str) -> Option<String> {
    let mut text = trim_js(&raw.replace("\r\n", "\n")).to_owned();
    if text.is_empty() {
        return None;
    }
    text = strip_think_blocks(&text);
    text = strip_draft_bounds(&text);
    if let Some(inner) = strip_whole_fence(&text) {
        text = trim_js(&inner).to_owned();
    }
    if text.starts_with('{') {
        if let Ok(parsed) = serde_json::from_str::<Value>(&text) {
            for key in ["prompt", "polished", "rewritten"] {
                let Some(candidate) = parsed.get(key) else {
                    continue;
                };
                if candidate.is_null() {
                    // `??` 会继续看下一个键
                    continue;
                }
                if let Some(candidate) = candidate.as_str() {
                    text = trim_js(candidate).to_owned();
                }
                break;
            }
        }
    }
    text = strip_polish_preface(&text);
    let text = trim_js(&text);
    if text.is_empty() {
        None
    } else {
        Some(text.to_owned())
    }
}

/// `prompt-suggestion.ts:123` 的 `usableSuggestion`。
pub fn usable_suggestion(raw: &str) -> Option<String> {
    let text = trim_js(raw).to_owned();
    if text.is_empty() {
        return None;
    }
    if let Some(from_json) = parse_suggestion_json(&text) {
        let cleaned = clean_suggestion_candidate(&from_json);
        if valid_suggestion(&cleaned) {
            return Some(cleaned);
        }
    }
    let direct = clean_suggestion_candidate(&text);
    if valid_suggestion(&direct) {
        return Some(direct);
    }
    let lines: Vec<String> = text
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .map(strip_line_prefix)
        .filter(|line| !line.is_empty())
        .collect();
    for line in lines.iter().rev() {
        let cleaned = clean_suggestion_candidate(line);
        if valid_suggestion(&cleaned) {
            return Some(cleaned);
        }
    }
    let mut quoted = quoted_candidates(&text);
    quoted.reverse();
    for quote in quoted {
        let cleaned = clean_suggestion_candidate(&quote);
        if valid_suggestion(&cleaned) {
            return Some(cleaned);
        }
    }
    None
}

/// `prompt-suggestion.ts:48` 的 `cleanSuggestionCandidate`。
pub fn clean_suggestion_candidate(text: &str) -> String {
    let mut out = trim_js(text).to_owned();
    out = strip_leading_fence(&out);
    out = out.replace("```", "");
    if let Some(inner) = strip_tag_wrapper(&out) {
        out = inner;
    }
    out = replace_bold(&out);
    out = replace_inline_code(&out);
    out = strip_suggestion_label(&out);
    out = trim_quotes(&out);
    trim_js(&out).to_owned()
}

// ---------------------------------------------------------------------------
// 纯函数：会话增量序列化（↔ `memory-extraction.ts:105`）
// ---------------------------------------------------------------------------

const SERIALIZE_MAX_TRANSCRIPT_TOKENS: f64 = 8_000.0;
const MAX_USER_CHARS: usize = 4_000;
const MAX_ASSISTANT_CHARS: usize = 2_000;
const MAX_TOOL_ARGS_CHARS: usize = 200;
const MAX_TOOL_RESULT_CHARS: usize = 300;

/// `serializeMessages`：从最新往旧回放，按 token 估算丢最旧的消息。
pub fn serialize_messages(messages: &[Value]) -> String {
    let mut blocks: Vec<String> = Vec::new();
    let mut used = 0.0f64;
    for message in messages.iter().rev() {
        let role = message
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let mut lines: Vec<String> = Vec::new();
        match role {
            "user" => {
                let Some(content) = message.get("content").and_then(Value::as_str) else {
                    continue;
                };
                let trimmed = trim_js(content);
                if trimmed.is_empty() {
                    continue;
                }
                if trimmed.starts_with("[memory]") || trimmed.starts_with("[workflow]") {
                    continue;
                }
                lines.push(format!("USER: {}", clip_js(content, MAX_USER_CHARS)));
            }
            "assistant" => {
                if let Some(content) = message.get("content").and_then(Value::as_str) {
                    if !trim_js(content).is_empty() {
                        lines.push(format!(
                            "ASSISTANT: {}",
                            clip_js(content, MAX_ASSISTANT_CHARS)
                        ));
                    }
                }
                if let Some(calls) = message.get("tool_calls").and_then(Value::as_array) {
                    for call in calls {
                        let name = call
                            .get("function")
                            .and_then(|function| function.get("name"))
                            .and_then(Value::as_str)
                            .filter(|name| !name.is_empty())
                            .unwrap_or("tool");
                        let arguments = call
                            .get("function")
                            .and_then(|function| function.get("arguments"))
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        let arguments = clip_js(arguments, MAX_TOOL_ARGS_CHARS);
                        if arguments.is_empty() {
                            lines.push(format!("- called {name}()"));
                        } else {
                            lines.push(format!("- called {name}({arguments})"));
                        }
                    }
                }
                if lines.is_empty() {
                    continue;
                }
            }
            "tool" => {
                // `message.name ?? "tool"`：空串是有效值，只有 null/undefined 才回退
                let name = message
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("tool");
                let content = message
                    .get("content")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                lines.push(format!(
                    "- result({name}): {}",
                    clip_js(content, MAX_TOOL_RESULT_CHARS)
                ));
            }
            _ => continue,
        }
        let block = lines.join("\n");
        let tokens = estimate_tokens(&block, None);
        // `memory-extraction.ts` 自己的预算是 8,000；learner 的 6,000 只用于尾部截断。
        if used + tokens > SERIALIZE_MAX_TRANSCRIPT_TOKENS {
            break;
        }
        blocks.insert(0, block);
        used += tokens + 2.0;
    }
    blocks.join("\n\n")
}

// ---------------------------------------------------------------------------
// 文本原语
// ---------------------------------------------------------------------------

fn clip_js(text: &str, max: usize) -> String {
    let trimmed = trim_js(text);
    if utf16_len(trimmed) > max {
        format!("{}…", js_slice_utf16(trimmed, max))
    } else {
        trimmed.to_owned()
    }
}

/// `String.prototype.slice(0, max)`：按 UTF-16 码元切。切开代理对时 JS 会留下孤立高位
/// 代理，Rust 字符串表示不了，这里退回完整字符（实际对话文本里不会出现）。
fn js_slice_utf16(text: &str, max: usize) -> &str {
    let mut units = 0usize;
    for (index, ch) in text.char_indices() {
        let next = units + ch.len_utf16();
        if next > max {
            return &text[..index];
        }
        units = next;
    }
    text
}

fn ends_with_ignore_case(haystack: &str, needle: &str) -> bool {
    haystack
        .get(haystack.len().saturating_sub(needle.len())..)
        .is_some_and(|tail| tail.eq_ignore_ascii_case(needle))
}

fn trim_start_js(text: &str) -> &str {
    text.trim_start_matches(is_js_space)
}

fn trim_end_js(text: &str) -> &str {
    text.trim_end_matches(is_js_space)
}

fn starts_with_js_space(text: &str) -> bool {
    text.chars().next().is_some_and(is_js_space)
}

fn strip_colon(text: &str) -> Option<&str> {
    text.strip_prefix(':').or_else(|| text.strip_prefix('：'))
}

/// `/<think(?:ing)?>[\s\S]*?<\/think(?:ing)?>/gi` + 未闭合块的剥除。
fn strip_think_blocks(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut index = 0usize;
    while index < text.len() {
        let Some((start, open_len)) = find_think_open(&text[index..]) else {
            out.push_str(&text[index..]);
            break;
        };
        if start > 0 {
            out.push_str(&text[index..index + start]);
        }
        let after_open = index + start + open_len;
        if let Some(close) = find_think_close(&text[after_open..]) {
            index = after_open + close;
            continue;
        }
        // 未闭合：从开启标签起到结尾全部丢弃（与 `/[\s\S]*$/` 同口径）
        return trim_js(&out).to_owned();
    }
    trim_js(&out).to_owned()
}

fn find_think_open(text: &str) -> Option<(usize, usize)> {
    find_tag(text, "<think")
}

fn find_think_close(text: &str) -> Option<usize> {
    find_tag(text, "</think").map(|(start, len)| start + len)
}

/// 找 `<think>` / `<thinking>`（`closing` = `</think...>`），返回 (起始, 长度)。
fn find_tag(text: &str, prefix: &str) -> Option<(usize, usize)> {
    let mut index = 0usize;
    while index + prefix.len() <= text.len() {
        let offset = text[index..].find(prefix)?;
        let start = index + offset;
        let after = start + prefix.len();
        let rest = &text[after..];
        let len = if rest.starts_with("ing>") {
            prefix.len() + 5
        } else if rest.starts_with('>') {
            prefix.len() + 1
        } else {
            index = start + prefix.len();
            continue;
        };
        return Some((start, len));
    }
    None
}

/// `^<draft>\s*` + `\s*</draft>$`（`i`）。
fn strip_draft_bounds(text: &str) -> String {
    let mut out = text.to_owned();
    if out
        .get(..7)
        .is_some_and(|head| head.eq_ignore_ascii_case("<draft>"))
    {
        out = trim_start_js(&out[7..]).to_owned();
    }
    if out.len() >= 8 && ends_with_ignore_case(&out, "</draft>") {
        out = trim_end_js(&out[..out.len() - 8]).to_owned();
    }
    trim_js(&out).to_owned()
}

/// `^```[ \t]*(?:json|markdown|md|text|txt|prompt)?[ \t]*\n?([\s\S]*?)\n?```$`（`i`）。
fn strip_whole_fence(text: &str) -> Option<String> {
    let rest = text.strip_prefix("```")?;
    let bytes = rest.as_bytes();
    let mut cursor = 0usize;
    while cursor < bytes.len() && matches!(bytes[cursor], b' ' | b'\t') {
        cursor += 1;
    }
    // 可选的语言标签：只在已知词表里才算标签；不认识的词按正则的回溯语义落进正文。
    let mut tagged = false;
    for allowed in ["json", "markdown", "md", "text", "txt", "prompt"] {
        if rest[cursor..].len() >= allowed.len()
            && rest.as_bytes()[cursor..cursor + allowed.len()]
                .eq_ignore_ascii_case(allowed.as_bytes())
        {
            cursor += allowed.len();
            tagged = true;
            break;
        }
    }
    if tagged {
        while cursor < bytes.len() && matches!(bytes[cursor], b' ' | b'\t') {
            cursor += 1;
        }
    }
    if cursor < bytes.len() && bytes[cursor] == b'\n' {
        cursor += 1;
    }
    let inner = rest[cursor..].strip_suffix("```")?;
    Some(inner.strip_suffix('\n').unwrap_or(inner).to_owned())
}

const POLISH_PREFACES: [&str; 21] = [
    "here's the rewritten prompt",
    "here's the improved prompt",
    "here's the polished prompt",
    "here's rewritten prompt",
    "here's improved prompt",
    "here's polished prompt",
    "here is the rewritten prompt",
    "here is the improved prompt",
    "here is the polished prompt",
    "here is rewritten prompt",
    "here is improved prompt",
    "here is polished prompt",
    "rewritten prompt",
    "polished prompt",
    "improved prompt",
    "以下是美化后的提示词",
    "以下是改写后的提示词",
    "以下是优化后的提示词",
    "美化后的提示词",
    "改写后的提示词",
    "优化后的提示词",
];

/// `^(?:here…|rewritten prompt|…)\s*[:：]\s*`（`i`）。
fn strip_polish_preface(text: &str) -> String {
    let lower = text.to_lowercase();
    for prefix in POLISH_PREFACES {
        if !lower.starts_with(prefix) {
            continue;
        }
        let rest = trim_start_js(&text[prefix.len()..]);
        let Some(after_colon) = strip_colon(rest) else {
            continue;
        };
        return trim_start_js(after_colon).to_owned();
    }
    text.to_owned()
}

/// `^```[a-zA-Z]*\s*`（`g`，`^` 只命中开头）。
fn strip_leading_fence(text: &str) -> String {
    let Some(rest) = text.strip_prefix("```") else {
        return text.to_owned();
    };
    let mut index = 0usize;
    let bytes = rest.as_bytes();
    while index < bytes.len() && bytes[index].is_ascii_alphabetic() {
        index += 1;
    }
    trim_start_js(&rest[index..]).to_owned()
}

/// `^<(suggestion|response|output|answer|result)>([\s\S]*)<\/\1>$`（`i`）。
fn strip_tag_wrapper(text: &str) -> Option<String> {
    let rest = text.strip_prefix('<')?;
    let end = rest.find('>')?;
    let tag = rest[..end].to_ascii_lowercase();
    if !matches!(
        tag.as_str(),
        "suggestion" | "response" | "output" | "answer" | "result"
    ) {
        return None;
    }
    let body = &rest[end + 1..];
    let closing = format!("</{tag}>");
    if body.len() < closing.len() {
        return None;
    }
    let (inner, tail) = body.split_at(body.len() - closing.len());
    if !tail.eq_ignore_ascii_case(&closing) {
        return None;
    }
    Some(inner.to_owned())
}

/// `\*\*([^*]+)\*\*` → `$1`（`g`）。
fn replace_bold(text: &str) -> String {
    let mut out = String::new();
    let mut index = 0usize;
    while let Some(offset) = text[index..].find("**") {
        let start = index + offset;
        out.push_str(&text[index..start]);
        let after = start + 2;
        let close = text[after..].find("**");
        match close {
            Some(close) if !text[after..after + close].contains('*') && close > 0 => {
                out.push_str(&text[after..after + close]);
                index = after + close + 2;
            }
            _ => {
                out.push_str("**");
                index = after;
            }
        }
    }
    out.push_str(&text[index..]);
    out
}

/// `` `([^`]+)` `` → `$1`（`g`）。
fn replace_inline_code(text: &str) -> String {
    let mut out = String::new();
    let mut index = 0usize;
    while let Some(offset) = text[index..].find('`') {
        let start = index + offset;
        out.push_str(&text[index..start]);
        let after = start + 1;
        match text[after..].find('`') {
            Some(close) if close > 0 => {
                out.push_str(&text[after..after + close]);
                index = after + close + 1;
            }
            _ => {
                out.push('`');
                index = after;
            }
        }
    }
    out.push_str(&text[index..]);
    out
}

const SUGGESTION_LABELS: [&str; 11] = [
    "suggestion",
    "response",
    "reply",
    "answer",
    "output",
    "result",
    "建议",
    "回复",
    "答案",
    "输出",
    "结果",
];

/// `^\s*(suggested\s+(response|reply|input|prompt)|suggestion|…)\s*[:：]\s*`（`i`）。
fn strip_suggestion_label(text: &str) -> String {
    let trimmed = trim_start_js(text);
    let lower = trimmed.to_lowercase();
    if lower.starts_with("suggested") {
        let rest = &trimmed["suggested".len()..];
        if starts_with_js_space(rest) {
            let rest = trim_start_js(rest);
            let rest_lower = rest.to_lowercase();
            for word in ["response", "reply", "input", "prompt"] {
                if rest_lower.starts_with(word) {
                    let after_word = trim_start_js(&rest[word.len()..]);
                    if let Some(after_colon) = strip_colon(after_word) {
                        return trim_start_js(after_colon).to_owned();
                    }
                }
            }
        }
    }
    for label in SUGGESTION_LABELS {
        if lower.starts_with(label) {
            let rest = trim_start_js(&trimmed[label.len()..]);
            if let Some(after_colon) = strip_colon(rest) {
                return trim_start_js(after_colon).to_owned();
            }
        }
    }
    text.to_owned()
}

/// `^["'“”‘’「」『』]+|["'“”‘’「」『』]+$`（`g`）+ `trim`。
fn trim_quotes(text: &str) -> String {
    const QUOTES: [char; 10] = ['"', '\'', '“', '”', '‘', '’', '「', '」', '『', '』'];
    text.trim_start_matches(|c| QUOTES.contains(&c))
        .trim_end_matches(|c| QUOTES.contains(&c))
        .to_owned()
}

fn parse_suggestion_json(text: &str) -> Option<String> {
    let unfenced = trim_js(&strip_leading_fence(text).replace("```", "")).to_owned();
    if !unfenced.starts_with('{') && !unfenced.starts_with('[') {
        return None;
    }
    let parsed = serde_json::from_str::<Value>(&unfenced).ok()?;
    if let Some(items) = parsed.as_array() {
        return items
            .iter()
            .find_map(|item| item.as_str().map(str::to_owned));
    }
    if let Some(record) = parsed.as_object() {
        for key in ["suggestion", "text", "prompt", "input"] {
            if let Some(candidate) = record.get(key).and_then(Value::as_str) {
                return Some(candidate.to_owned());
            }
        }
    }
    None
}

fn valid_suggestion(text: &str) -> bool {
    if text.is_empty() || utf16_len(text) > 100 {
        return false;
    }
    if text.contains('\n') || text.contains('\r') {
        return false;
    }
    if text.contains('`') || text.contains('*') || text.contains('#') || leading_bullet(text) {
        return false;
    }
    if is_meta_suggestion(text) {
        return false;
    }
    let lower = text.to_lowercase();
    if ASSISTANT_PREFIXES
        .iter()
        .any(|prefix| lower.starts_with(prefix))
    {
        return false;
    }
    if starts_with_answer_label(text) {
        return false;
    }
    if SILENCE_MARKERS.iter().any(|marker| lower.contains(marker)) {
        return false;
    }
    if EVALUATIVE_MARKERS
        .iter()
        .any(|marker| lower.contains(marker))
    {
        return false;
    }
    if text.starts_with('/') {
        return true;
    }
    single_sentence(text) && length_ok(text)
}

fn leading_bullet(text: &str) -> bool {
    let trimmed = trim_start_js(text);
    trimmed.starts_with('-') || trimmed.starts_with('•')
}

const ASSISTANT_PREFIXES: [&str; 16] = [
    "let me",
    "i'll",
    "i will",
    "i can",
    "i would",
    "i think",
    "here's",
    "here is",
    "我会",
    "我来",
    "我将",
    "让我",
    "好的",
    "当然",
    "没问题",
    "以下是",
];

const SILENCE_MARKERS: [&str; 6] = [
    "silence",
    "no suggestion",
    "nothing to suggest",
    "保持沉默",
    "暂无建议",
    "没有建议",
];

const EVALUATIVE_MARKERS: [&str; 12] = [
    "thanks",
    "thank you",
    "looks good",
    "sounds good",
    "that works",
    "nice",
    "great",
    "perfect",
    "谢谢",
    "感谢",
    "看起来不错",
    "太好了",
];

const META_PARTS: [&str; 45] = [
    "suggestion mode",
    "predict what",
    "the user would",
    "the user might",
    "the user will",
    "next input",
    "next prompt",
    "user would type",
    "用户可能",
    "用户会",
    "用户刚",
    "用户下一句",
    "用户说",
    "下一句建议",
    "下一句可能",
    "下一句输入",
    "根据上下文",
    "根据对话",
    "结合上下文",
    "结合对话",
    "建议你可以",
    "建议你试试",
    "以下是",
    "可能会说",
    "可能说",
    "你可以让我",
    "让我帮你",
    "需要我帮",
    "我可以帮",
    "如果你愿意",
    "希望这些",
    "希望以上",
    "希望这",
    "对你有帮助",
    "如果需要",
    "随时告诉我",
    "祝你",
    "仅供参考",
    "hope this helps",
    "hope that helps",
    "let me know",
    "feel free",
    "if you need",
    "if you want",
    "good luck",
];

fn is_meta_suggestion(text: &str) -> bool {
    let lower = text.to_lowercase();
    META_PARTS.iter().any(|part| lower.contains(part))
}

fn starts_with_answer_label(text: &str) -> bool {
    let trimmed = trim_start_js(text);
    let lower = trimmed.to_lowercase();
    for label in ["suggestion", "response", "answer", "建议", "回复", "答案"] {
        if lower.starts_with(label) {
            let rest = trim_start_js(&trimmed[label.len()..]);
            if strip_colon(rest).is_some() {
                return true;
            }
        }
    }
    false
}

fn single_sentence(text: &str) -> bool {
    if text.contains('?') || text.contains('？') {
        return false;
    }
    let body = text
        .trim_end_matches(&['。', '！', '!'][..])
        .trim_end_matches('.');
    if body.contains('。') || body.contains('！') || body.contains('!') {
        return false;
    }
    !followed_by_space(body)
}

/// `/\.\s/`：句点后跟一个 JS 空白（域名 / 版本号里的点后面不是空白，不算断句）。
fn followed_by_space(text: &str) -> bool {
    let mut previous_dot = false;
    for ch in text.chars() {
        if previous_dot && is_js_space(ch) {
            return true;
        }
        previous_dot = ch == '.';
    }
    false
}

fn length_ok(text: &str) -> bool {
    let cjk = text.chars().filter(|ch| is_cjk(*ch)).count();
    if cjk > 0 {
        return utf16_len(text) >= 2 && utf16_len(text) <= 80;
    }
    let words = word_count(text);
    (2..=12).contains(&words)
}

fn is_cjk(ch: char) -> bool {
    matches!(
        ch as u32,
        0x3040..=0x30FF | 0x3400..=0x9FFF | 0xAC00..=0xD7AF
    )
}

fn word_count(text: &str) -> usize {
    let replaced: String = text
        .chars()
        .map(|ch| if is_cjk(ch) { ' ' } else { ch })
        .collect();
    replaced
        .split(is_js_space)
        .filter(|part| !part.is_empty())
        .count()
}

fn strip_line_prefix(line: &str) -> String {
    let text = strip_list_marker(line);
    let text = strip_heading(&text);
    let text = strip_quote_marker(&text);
    trim_js(&text).to_owned()
}

/// `^\s*(?:[-*•]|\d+[.)、])\s+`
fn strip_list_marker(text: &str) -> String {
    let trimmed = trim_start_js(text);
    if let Some(rest) = trimmed
        .strip_prefix('-')
        .or_else(|| trimmed.strip_prefix('*'))
        .or_else(|| trimmed.strip_prefix('•'))
    {
        if starts_with_js_space(rest) {
            return trim_start_js(rest).to_owned();
        }
    }
    let digits = trimmed.chars().take_while(|ch| ch.is_ascii_digit()).count();
    if digits > 0 {
        let rest = &trimmed[digits..];
        for marker in ['.', ')', '、'] {
            if let Some(after) = rest.strip_prefix(marker) {
                if starts_with_js_space(after) {
                    return trim_start_js(after).to_owned();
                }
            }
        }
    }
    trimmed.to_owned()
}

/// `^\s*#{1,6}\s+`
fn strip_heading(text: &str) -> String {
    let trimmed = trim_start_js(text);
    let hashes = trimmed.chars().take_while(|ch| *ch == '#').count();
    if (1..=6).contains(&hashes) {
        let rest = &trimmed[hashes..];
        if starts_with_js_space(rest) {
            return trim_start_js(rest).to_owned();
        }
    }
    trimmed.to_owned()
}

/// `^\s*>\s?`
fn strip_quote_marker(text: &str) -> String {
    let trimmed = trim_start_js(text);
    if let Some(rest) = trimmed.strip_prefix('>') {
        return match rest.chars().next() {
            Some(ch) if is_js_space(ch) => rest[ch.len_utf8()..].to_owned(),
            _ => rest.to_owned(),
        };
    }
    trimmed.to_owned()
}

/// `[“"「『]([^”"」』\n]{2,120})[”"」』]`（`g`）。
fn quoted_candidates(text: &str) -> Vec<String> {
    const OPEN: [char; 4] = ['“', '"', '「', '『'];
    const CLOSE: [char; 4] = ['”', '"', '」', '』'];
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let mut out: Vec<String> = Vec::new();
    let mut index = 0usize;
    while index < chars.len() {
        let (start_byte, start_char) = chars[index];
        if OPEN.contains(&start_char) {
            let mut cursor = index + 1;
            let mut units = 0usize;
            while cursor < chars.len() {
                let (end_byte, ch) = chars[cursor];
                if ch == '\n' {
                    break;
                }
                if CLOSE.contains(&ch) {
                    if (2..=120).contains(&units) {
                        out.push(text[start_byte + start_char.len_utf8()..end_byte].to_owned());
                        index = cursor;
                    }
                    break;
                }
                units += ch.len_utf16();
                cursor += 1;
            }
        }
        index += 1;
    }
    out.into_iter()
        .map(|candidate| trim_js(&candidate).to_owned())
        .filter(|candidate| !candidate.is_empty())
        .collect()
}

// ---------------------------------------------------------------------------
// 会话读取
// ---------------------------------------------------------------------------

fn entry_kind(entry: &JsValue) -> String {
    entry
        .get("type")
        .and_then(JsValue::as_string)
        .map(JsString::to_string_lossy)
        .unwrap_or_default()
}

fn js_to_value(value: &JsValue) -> Option<Value> {
    serde_json::from_str(&value.stringify()?).ok()
}

/// 会话文件里的全部 `message` 条目（Node 的 `session.messages`）。
fn session_messages(entries: &[JsValue]) -> Vec<Value> {
    entries
        .iter()
        .filter(|entry| entry_kind(entry) == "message")
        .filter_map(|entry| entry.get("message"))
        .filter_map(js_to_value)
        .collect()
}

/// 会话头里的 `cwd`（Node 的 `session.cwd`）。
fn header_cwd(entries: &[JsValue]) -> Option<String> {
    entries
        .first()
        .and_then(|header| header.get("cwd"))
        .and_then(JsValue::as_string)
        .map(JsString::to_string_lossy)
}

/// `runtime.chatMode` 的磁盘等价物：最后一条 `session_settings.mode`。
fn session_mode(entries: &[JsValue]) -> String {
    for entry in entries.iter().rev() {
        if entry_kind(entry) != "session_settings" {
            continue;
        }
        if let Some(mode) = entry
            .get("mode")
            .and_then(JsValue::as_string)
            .map(JsString::to_string_lossy)
        {
            return mode;
        }
    }
    "default".to_owned()
}

async fn load_entries(path: PathBuf) -> Option<Vec<JsValue>> {
    tokio::task::spawn_blocking(move || {
        SessionStore::load(&path)
            .ok()
            .map(|store| store.entries().to_vec())
    })
    .await
    .ok()
    .flatten()
}

async fn load_entries_with_cwd(path: PathBuf) -> Option<(Vec<JsValue>, Option<String>)> {
    tokio::task::spawn_blocking(move || {
        let store = SessionStore::load(&path).ok()?;
        let cwd = header_cwd(store.entries());
        Some((store.entries().to_vec(), cwd))
    })
    .await
    .ok()
    .flatten()
}

// ---------------------------------------------------------------------------
// provider / 模型调用
// ---------------------------------------------------------------------------

fn error(status: StatusCode, code: &str, message: impl Into<String>) -> Response {
    json_response(status, &ErrorBody::new(code, message))
}

fn invalid_request(message: impl Into<String>) -> Response {
    error(StatusCode::BAD_REQUEST, "invalid_request", message)
}

fn parse_body(body: &Bytes) -> Result<Value, Response> {
    if body.is_empty() {
        return Ok(Value::Object(Default::default()));
    }
    serde_json::from_slice(body).map_err(|_| invalid_request("invalid JSON body"))
}

/// `runtime.auxProvider() ?? runtime.activeProvider()`：辅助任务模型优先。
///
/// 辅助模型 id 来自 [`RuntimeSettings::aux_provider`]（`PUT /config/aux-model` 热切换），
/// env 只在 `RuntimeSettings` 构造时作初值；provider 表仍与 `/session/prompt` 同源。
/// 辅助任务 provider：`auxProvider() ?? runtime.activeProvider()`，回落模型取调用方给的
/// runtime 当前 provider（会话 / 侧栏各自记住的模型），不是全局激活项。
fn utility_provider_from(active: Option<Value>) -> Option<Value> {
    // provider 表走进程内注册表（`PUT /config/providers` 会热替换；env 只在播种时读）。
    let providers = crate::provider_registry::providers();
    let provider_id = active
        .and_then(|provider| {
            provider
                .get("id")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or_default();
    crate::settings_bridge::utility_provider(&RuntimeSettings::shared(), &providers, &provider_id)
}

/// `utilityProvider(provider, maxTokens)`：换预算、剥掉思考强度。
fn utility_provider_for(provider: &Value, max_tokens: f64) -> Value {
    let mut capped = provider.clone();
    if let Some(object) = capped.as_object_mut() {
        object.insert("maxTokens".to_owned(), Value::from(max_tokens as u64));
        object.remove("reasoningEffort");
        object.remove("thinkingBudget");
    }
    capped
}

/// 出站请求体（与 `streamChatCompletions` 的对象字面量同序）。
pub fn outbound_body(provider: &Value, messages: &[Value], max_tokens: f64) -> Value {
    let capped = utility_provider_for(provider, max_tokens);
    build_stream_request(&capped, messages, &[], &BuildOptions::default()).body
}

struct ModelReply {
    content: String,
    finish_reason: Option<String>,
    thinking_chars: usize,
}

enum CallError {
    Timeout,
    Failed(String),
}

/// 一次尝试的失败：原错误 + 是否值得切下一家（Node `failoverReason`）。
struct CallFailure {
    error: CallError,
    reason: Option<&'static str>,
}

/// `kindForStatus`（`provider-error.ts:18-29`）：只认会自愈的状态码。
fn failover_reason(error: &NetError) -> Option<&'static str> {
    match error {
        // Node 的 `ProviderTimeoutError` 与网络层临时失败都属于「换一家可能就好」。
        NetError::Transport(_)
        | NetError::ResponseTimeout { .. }
        | NetError::StreamStalled { .. }
        | NetError::NoProgress { .. } => Some("timeout"),
        NetError::Request { status, .. } => {
            crate::settings_bridge::failover_reason_for_status(*status)
        }
        NetError::Aborted | NetError::Replay(_) => None,
    }
}

/// 一次非流式取值（不切换 provider）：`stream_model` + `on_frame` 只数思考字符。
///
/// `Client::stream_model` 的 future 不是 `Send`，axum handler 上挂不住，所以丢进阻塞
/// 线程池、用运行时的 handle 驱动（与 `routes_git_message.rs` 同一条路子）。
async fn call_model_once(
    provider: &Value,
    messages: &[Value],
    max_tokens: f64,
    timeout_ms: u64,
) -> Result<ModelReply, CallFailure> {
    let capped = utility_provider_for(provider, max_tokens);
    let request = build_stream_request(&capped, messages, &[], &BuildOptions::default());
    let protocol = Protocol::parse(capped.get("protocol").and_then(Value::as_str));
    let target = completion_url(
        capped
            .get("baseUrl")
            .and_then(Value::as_str)
            .unwrap_or_default(),
        protocol,
    );
    // 出站 transport 读当前代理（`PUT /config/proxy` 之后下一次请求即生效）。
    let proxy =
        crate::settings_bridge::proxy_url(&RuntimeSettings::shared(), Some(&target), &|name| {
            std::env::var(name).ok()
        });
    let client = ReqwestTransport::new(proxy.as_deref())
        .map(|transport| Client::new(std::sync::Arc::new(transport)))
        .map_err(|error| CallFailure {
            error: CallError::Failed(error.to_string()),
            reason: None,
        })?;

    // Node 的 AbortController：到点就中止整条请求（含重试等待）。
    let cancel = CancelToken::new();
    let timer = {
        let token = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(timeout_ms)).await;
            token.cancel();
        })
    };
    let handle = tokio::runtime::Handle::current();
    let joined = tokio::task::spawn_blocking(move || {
        let mut thinking_chars = 0usize;
        let options = SendOptions {
            retry: RetryOptions::default(),
            sse: SseOptions::default(),
            cancel: Some(&cancel),
        };
        let outcome = handle.block_on(client.stream_model(
            &request,
            protocol,
            false,
            &options,
            &mut |frame| {
                if let Some(delta) = thinking_chars_of_frame(frame) {
                    thinking_chars += delta;
                }
                true
            },
        ));
        (outcome, thinking_chars)
    })
    .await;
    timer.abort();

    match joined {
        Ok((Ok(outcome), thinking_chars)) => Ok(ModelReply {
            content: outcome.message.content.unwrap_or_default(),
            finish_reason: outcome.finish_reason,
            thinking_chars,
        }),
        Ok((Err(NetError::Aborted), _)) => Err(CallFailure {
            error: CallError::Timeout,
            reason: Some("timeout"),
        }),
        Ok((Err(error), _)) => {
            let reason = failover_reason(&error);
            Err(CallFailure {
                error: CallError::Failed(error.to_string()),
                reason,
            })
        }
        Err(error) => Err(CallFailure {
            error: CallError::Failed(format!("worker failed: {error}")),
            reason: None,
        }),
    }
}

/// 一次非流式取值 + 一跳故障转移（`runtime.ts:4820-4855` 的 `fallbackProvider`）。
///
/// 首请求失败且错误属于 timeout / 429 / 5xx / 网络层临时故障时，按
/// `planFallbacks(..., MAX_FALLBACK_HOPS)` 的链取**第一项**重试一次；再失败就把第二次的
/// 错误原样返回。这与 Node 主回合最多 2 跳不同（本任务只要求一次跳转），
/// 且 Node 的辅助调用本身不做故障转移——这里的差异已写进 handoff。
async fn call_model(
    provider: &Value,
    messages: &[Value],
    max_tokens: f64,
    timeout_ms: u64,
) -> Result<ModelReply, CallError> {
    let primary_id = provider
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    match call_model_once(provider, messages, max_tokens, timeout_ms).await {
        Ok(reply) => Ok(reply),
        Err(failure) => {
            if failure.reason.is_none() {
                return Err(failure.error);
            }
            let settings = RuntimeSettings::shared();
            let providers = crate::provider_registry::providers();
            let Some(next) =
                crate::settings_bridge::first_fallback(&settings, &providers, &primary_id)
            else {
                return Err(failure.error);
            };
            call_model_once(&next, messages, max_tokens, timeout_ms)
                .await
                .map_err(|failure| failure.error)
        }
    }
}

/// 从一帧 SSE 里数思考字符数（UTF-16 码元，和 Node 的 `delta.length` 同口径）。
fn thinking_chars_of_frame(frame: &str) -> Option<usize> {
    let payload = frame.strip_prefix("data: ")?;
    let value: Value = serde_json::from_str(payload).ok()?;
    let delta = value.get("delta")?;
    if let Some(text) = delta.as_str() {
        // openai-responses：`response.reasoning_summary_text.delta`
        if value.get("type").and_then(Value::as_str)
            == Some("response.reasoning_summary_text.delta")
            && !text.is_empty()
        {
            return Some(utf16_len(text));
        }
        return None;
    }
    for key in ["reasoning_content", "reasoning", "thinking"] {
        if let Some(text) = delta.get(key).and_then(Value::as_str) {
            if !text.is_empty() {
                return Some(utf16_len(text));
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// POST /session/suggestion
// ---------------------------------------------------------------------------

fn suggestion_response(suggestion: Option<String>) -> Response {
    json_response(
        StatusCode::OK,
        &serde_json::json!({ "suggestion": suggestion }),
    )
}

/// `suggestNextPrompt` 的前置判据：最后一条 assistant 必须有非空字符串正文。
fn last_assistant_is_usable(messages: &[Value]) -> bool {
    messages
        .iter()
        .rev()
        .find(|message| message.get("role").and_then(Value::as_str) == Some("assistant"))
        .and_then(|message| message.get("content").and_then(Value::as_str))
        .is_some_and(|content| !trim_js(content).is_empty())
}

/// `POST /session/suggestion`（↔ `server.ts:3198`，`runtime.ts:3435`）。
pub async fn session_suggestion(State(state): State<AppState>, body: Bytes) -> Response {
    let value = match parse_body(&body) {
        Ok(value) => value,
        Err(response) => return response,
    };
    let session_id = match value.get("sessionId") {
        Some(Value::String(text)) if !trim_js(text).is_empty() => trim_js(text).to_owned(),
        // 缺失 / 空串 / 非字符串一律 400（Node 的 `invalidSessionId` + `!trim()`）。
        _ => return invalid_request("sessionId must be a non-empty string"),
    };
    let path = match crate::routes_prompt::resolve_session(&state, Some(&session_id)).await {
        Ok(path) => path,
        Err(response) => return response,
    };
    let Some(entries) = load_entries(path.clone()).await else {
        return suggestion_response(None);
    };
    // Node `suggestNextPrompt`：回合运行中 / 压缩中 / plan 模式 / 有待审批 / 有待回答时
    // 直接不给建议（不发起一次性模型请求）。
    if session_mode(&entries) == "plan"
        || crate::routes_session_compact::is_compacting_session(&session_id)
        || crate::routes_prompt::session_queue(&path).is_some_and(|queue| queue.in_flight() > 0)
        || crate::approvals::shared().pending_for_session(&session_id)
        || crate::ask_broker::shared().pending_for_session(&session_id)
    {
        return suggestion_response(None);
    }
    let messages = effective_messages(&entries);
    if !last_assistant_is_usable(&messages) {
        return suggestion_response(None);
    }
    let Some(transcript) = build_suggestion_transcript(&messages) else {
        return suggestion_response(None);
    };
    // 目标会话的 runtime：建议请求的回落 provider 是会话当前模型。
    let Some(provider) =
        utility_provider_from(crate::routes_prompt::provider_for_entries(&entries))
    else {
        return suggestion_response(None);
    };
    let suggestion = match call_model(
        &provider,
        &suggestion_messages(&transcript),
        SUGGESTION_MAX_TOKENS,
        SUGGESTION_TIMEOUT_MS,
    )
    .await
    {
        Ok(reply) => usable_suggestion(&reply.content),
        // 中止 / 网关拒绝 / 超时都静默失败：建议只是锦上添花
        Err(_) => None,
    };
    suggestion_response(suggestion)
}

// ---------------------------------------------------------------------------
// POST /prompt/polish
// ---------------------------------------------------------------------------

enum PolishFailure {
    Timeout,
    Message(String),
}

/// 两档都失败时的原因：决定最终文案用「截断」还是「没有可用结果」。
enum PolishReason {
    Empty,
    Length,
}

fn polish_failed(message: impl Into<String>) -> Response {
    error(StatusCode::BAD_GATEWAY, "prompt_polish_failed", message)
}

/// `polishPrompt`：两档预算，空正文 / 被思考吃光时重试；截断一律失败。
async fn generate_polish(provider: &Value, text: &str) -> Result<String, PolishFailure> {
    let deadline = Instant::now() + Duration::from_millis(POLISH_TIMEOUT_MS);
    let mut reason = PolishReason::Empty;
    let mut thinking_chars = 0usize;
    for attempt in 0..2 {
        let max_tokens = if attempt == 0 {
            POLISH_MAX_TOKENS
        } else {
            POLISH_RETRY_MAX_TOKENS
        };
        let messages = polish_messages(text, attempt == 1);
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(PolishFailure::Timeout);
        }
        let reply = match call_model(
            provider,
            &messages,
            max_tokens,
            remaining.as_millis() as u64,
        )
        .await
        {
            Ok(reply) => reply,
            Err(CallError::Timeout) => return Err(PolishFailure::Timeout),
            // 网络 / 鉴权错误直接抛：重试同一个端点没有意义
            Err(CallError::Failed(message)) => return Err(PolishFailure::Message(message)),
        };
        thinking_chars += reply.thinking_chars;
        // 截断的结果即使非空也不能用：会静默丢掉草稿里的需求
        if reply.finish_reason.as_deref() == Some("length") {
            reason = PolishReason::Length;
            continue;
        }
        if let Some(polished) = clean_polished_prompt(&reply.content) {
            return Ok(polished);
        }
        reason = PolishReason::Empty;
    }
    let model = provider
        .get("model")
        .and_then(Value::as_str)
        .filter(|model| !model.is_empty())
        .unwrap_or("当前模型");
    let thought = if thinking_chars > 0 {
        format!("（本次思考约 {thinking_chars} 字符）")
    } else {
        String::new()
    };
    let message = match reason {
        PolishReason::Length => format!(
            "{model} 的改写结果因输出上限被截断{thought}。请缩短提示词，或换一个非思考模型后重试。"
        ),
        PolishReason::Empty => {
            format!("{model} 没有返回可用的改写结果{thought}。请重试或换一个模型。")
        }
    };
    Err(PolishFailure::Message(message))
}

/// `POST /prompt/polish`（↔ `server.ts:4588`，`prompt-polish.ts:78`）。
pub async fn prompt_polish(State(state): State<AppState>, body: Bytes) -> Response {
    let value = match parse_body(&body) {
        Ok(value) => value,
        Err(response) => return response,
    };
    let text = match value.get("text") {
        Some(Value::String(text)) => trim_js(text).to_owned(),
        _ => String::new(),
    };
    if text.is_empty() {
        return invalid_request("请输入要美化的提示词。");
    }
    if utf16_len(&text) > POLISH_MAX_INPUT_CHARS {
        return invalid_request(format!(
            "提示词过长（最多 {POLISH_MAX_INPUT_CHARS} 字符），请先缩短后再试。"
        ));
    }
    if let Some(side) = value.get("side") {
        if !side.is_boolean() {
            return invalid_request("side must be a boolean.");
        }
    }
    // `target = body.side === true ? sideRuntime : runtime`：回落 provider 取目标 runtime 的
    // 当前模型（侧边用侧边会话的选择，主路径用当前会话记住的模型）。
    let active = if value.get("side").and_then(Value::as_bool) == Some(true) {
        crate::routes_side_write::side_active_provider(&state)
    } else {
        let current = meow_store::history::current_session_file(state.inner.catalog.sessions_dir());
        match current.and_then(|path| SessionStore::load(&path).ok()) {
            Some(store) => crate::routes_prompt::provider_for_entries(store.entries()),
            None => crate::provider_registry::active_provider(),
        }
    };
    let Some(provider) = utility_provider_from(active) else {
        return polish_failed("No configured model provider.");
    };
    match generate_polish(&provider, &text).await {
        Ok(polished) => json_response(StatusCode::OK, &serde_json::json!({ "text": polished })),
        Err(PolishFailure::Timeout) => {
            polish_failed("美化提示词超时（90 秒），请重试或缩短提示词。")
        }
        Err(PolishFailure::Message(message)) => polish_failed(message),
    }
}

// ---------------------------------------------------------------------------
// POST /learning/consolidate
// ---------------------------------------------------------------------------

static LEARNING_BUSY: AtomicBool = AtomicBool::new(false);

struct BusyGuard;

impl Drop for BusyGuard {
    fn drop(&mut self) {
        LEARNING_BUSY.store(false, Ordering::SeqCst);
    }
}

fn applied_response(applied: Vec<String>) -> Response {
    let mut object = JsObject::new();
    object.set(
        "applied",
        JsValue::Array(applied.into_iter().map(JsValue::string).collect()),
    );
    match JsValue::Object(object).stringify() {
        Some(text) => json_text(StatusCode::OK, text),
        None => json_response(StatusCode::OK, &serde_json::json!({ "applied": [] })),
    }
}

/// `path.join` 会归一成宿主分隔符；会话头里的 cwd 可能是 `D:/work`。
fn normalize_workspace(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        PathBuf::from(path.to_string_lossy().replace('/', "\\"))
    }
    #[cfg(not(windows))]
    {
        path
    }
}

fn handwritten_skill_names(workspace: &Path) -> Vec<String> {
    let roots = [meow_store::skills::SkillRoot::new(
        workspace.join(".meowcode").join("skills"),
        meow_store::skills::SkillSource::Project,
    )];
    meow_store::skills::discover_skills(&roots, &meow_store::skills::DiscoverOptions::default())
        .into_iter()
        .map(|skill| skill.name)
        .collect()
}

fn concat_values(parts: &[&JsValue], key: &str) -> Vec<JsValue> {
    let mut out: Vec<JsValue> = Vec::new();
    for part in parts {
        if let Some(items) = part.get(key).and_then(JsValue::as_array) {
            out.extend(items.iter().cloned());
        }
    }
    out
}

fn merged_profile(user: &JsValue, project: &JsValue) -> JsValue {
    let mut object = JsObject::new();
    object.set("version", JsValue::Number(1.0));
    object.set("updatedAt", JsValue::string(""));
    object.set(
        "traits",
        JsValue::Array(concat_values(&[user, project], "traits")),
    );
    JsValue::Object(object)
}

fn merged_guidelines(project: &JsValue, user: &JsValue) -> JsValue {
    let mut object = JsObject::new();
    object.set("version", JsValue::Number(1.0));
    object.set("updatedAt", JsValue::string(""));
    object.set(
        "items",
        JsValue::Array(concat_values(&[project, user], "items")),
    );
    JsValue::Object(object)
}

/// 现有知识库摘要 + 当日整理提示词（纯阻塞 IO，放在阻塞线程池里跑）。
///
/// 返回 `None` = 当日配额用完。Node 的 `consumeDailyBudget(...).catch(() => true)`
/// 在 IO 失败时继续，这里同样 `unwrap_or(true)`。
async fn build_consolidation_plan(
    workspace: PathBuf,
    home: PathBuf,
    transcript: &str,
) -> Option<meow_learning::ConsolidationPlan> {
    let transcript = transcript.to_owned();
    tokio::task::spawn_blocking(move || {
        let roots = meow_learning::learning_roots(&workspace, &home);
        let mut clock = SystemClock;
        let available = meow_learning::consume_daily_budget(
            &roots.project,
            meow_learning::DEFAULT_DAILY_CALL_BUDGET,
            &mut clock,
        )
        .unwrap_or(true);
        if !available {
            return None;
        }
        let user_profile = meow_learning::read_profile(&roots.user);
        let project_profile = meow_learning::read_profile(&roots.project);
        let user_guidelines = meow_learning::read_guidelines(&roots.user);
        let project_guidelines = meow_learning::read_guidelines(&roots.project);
        let project_skills = meow_learning::list_learned_skills(&roots.project);
        let user_skills = meow_learning::list_learned_skills(&roots.user);
        let profile = merged_profile(&user_profile, &project_profile);
        let guidelines = merged_guidelines(&project_guidelines, &user_guidelines);
        let skills: Vec<ExistingSkill> = project_skills
            .iter()
            .chain(user_skills.iter())
            .map(|skill| ExistingSkill {
                name: skill.name.to_string_lossy(),
                description: skill.description.to_string_lossy(),
                status: skill.status.to_string_lossy(),
            })
            .collect();
        let max_skills = meow_learning::DEFAULT_MAX_LEARNED_SKILLS as f64;
        let today: String = clock.now_iso().chars().take(10).collect();
        Some(meow_learning::build_consolidation_plan(
            ExistingKnowledge {
                profile: &profile,
                guidelines: &guidelines,
                skills: &skills,
                max_skills,
            },
            &transcript,
            &today,
        ))
    })
    .await
    .ok()
    .flatten()
}

/// 两档预算生成学习操作：截断且零产出才重试（Node 的 `finishReason !== "length" || ops.length`）。
async fn generate_learning_ops(provider: &Value, system: &str, user: &str) -> Vec<PlannedOp> {
    let deadline = Instant::now() + Duration::from_millis(LEARNING_TIMEOUT_MS);
    for attempt in 0..2 {
        let max_tokens = if attempt == 0 {
            meow_learning::consolidate::LEARNING_MAX_TOKENS
        } else {
            meow_learning::consolidate::RETRY_MAX_TOKENS
        };
        let messages = consolidation_messages(system, user, attempt == 1);
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Vec::new();
        }
        let reply = match call_model(
            provider,
            &messages,
            max_tokens,
            remaining.as_millis().max(1) as u64,
        )
        .await
        {
            Ok(reply) => reply,
            Err(_) => return Vec::new(),
        };
        let ops = meow_learning::clean_learning_ops(&reply.content);
        if reply.finish_reason.as_deref() != Some("length") || !ops.is_empty() {
            return ops;
        }
    }
    Vec::new()
}

async fn apply_learning_ops(workspace: PathBuf, home: PathBuf, ops: Vec<PlannedOp>) -> Vec<String> {
    tokio::task::spawn_blocking(move || {
        let store_ops: Vec<meow_learning::LearningOp> =
            ops.iter().map(|op| op.to_store_op()).collect();
        let context = meow_learning::ApplyContext {
            handwritten_skills: handwritten_skill_names(&workspace),
            workspace,
            home_dir: home,
            max_skills: meow_learning::DEFAULT_MAX_LEARNED_SKILLS as f64,
            actor: meow_learning::LearningActor::Learner,
            // 整理没有「本轮回合摘要」；与 Node 的 consolidate 一致不传 evidence。
            evidence: None,
        };
        let mut clock = SystemClock;
        let mut ids = RandomIds::default();
        meow_learning::apply_learning_ops(&store_ops, &context, &mut clock, &mut ids)
            .applied
            .into_iter()
            .map(|name| name.to_string_lossy())
            .collect()
    })
    .await
    .unwrap_or_default()
}

/// `POST /learning/consolidate`（↔ `server.ts:4899`，`learning/index.ts:402`）。
///
/// body 不参与（Node 也不读）；所有失败折叠成 `200 { applied: [] }`。
pub async fn learning_consolidate(State(state): State<AppState>) -> Response {
    // `runtime.learning`：`PUT /config/learning` 热切换，env 只在 RuntimeSettings 构造时作初值。
    if !RuntimeSettings::shared().learning_enabled() {
        return applied_response(Vec::new());
    }
    if LEARNING_BUSY.swap(true, Ordering::SeqCst) {
        return applied_response(Vec::new());
    }
    let _guard = BusyGuard;

    let Some(path) = meow_store::history::current_session_file(state.inner.catalog.sessions_dir())
    else {
        return applied_response(Vec::new());
    };
    let Some((entries, cwd)) = load_entries_with_cwd(path).await else {
        return applied_response(Vec::new());
    };
    let messages = session_messages(&entries);
    let start = messages.len().saturating_sub(400);
    let transcript = slice_tail_to_tokens(
        &serialize_messages(&messages[start..]),
        LEARNING_TRANSCRIPT_TOKENS as f64,
    );
    if trim_js(&transcript).is_empty() {
        return applied_response(Vec::new());
    }
    let workspace = cwd
        .map(PathBuf::from)
        .map(normalize_workspace)
        .unwrap_or_else(|| state.inner.workspace.clone());
    let home = state.inner.home_dir.clone();
    let Some(plan) = build_consolidation_plan(workspace.clone(), home.clone(), &transcript).await
    else {
        return applied_response(Vec::new());
    };
    let Some(provider) =
        utility_provider_from(crate::routes_prompt::provider_for_entries(&entries))
    else {
        return applied_response(Vec::new());
    };
    let ops = generate_learning_ops(&provider, plan.system, &plan.user).await;
    if ops.is_empty() {
        return applied_response(Vec::new());
    }
    applied_response(apply_learning_ops(workspace, home, ops).await)
}

// ---------------------------------------------------------------------------
// 单测：纯函数对着 Node 录制的输出逐字节比
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_cases(cases: &[(&str, Option<&str>)], clean: fn(&str) -> Option<String>) {
        let mut failures = Vec::new();
        for (input, expected) in cases {
            let actual = clean(input);
            let expected = expected.map(str::to_owned);
            if actual != expected {
                failures.push(format!(
                    "{input:?}:\n  expected {expected:?}\n  actual   {actual:?}"
                ));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n\n"));
    }

    #[test]
    fn clean_polished_prompt_matches_the_node_recording() {
        // 由 `polishMod.cleanPolishedPrompt` 逐条跑出来。
        assert_cases(
            &[
                ("  Fix the bug.  ", Some("Fix the bug.")),
                ("<draft>\nFix the bug.\n</draft>", Some("Fix the bug.")),
                ("```markdown\nFix the bug.\n```", Some("Fix the bug.")),
                (r#"{"prompt":"Fix the bug."}"#, Some("Fix the bug.")),
                (r#"{"polished":"Fix the bug."}"#, Some("Fix the bug.")),
                (
                    "Here is the rewritten prompt: Fix the bug.",
                    Some("Fix the bug."),
                ),
                (
                    "以下是改写后的提示词：修复这个 bug。",
                    Some("修复这个 bug。"),
                ),
                (
                    "<thinking>hmm</thinking>\nFix the bug.",
                    Some("Fix the bug."),
                ),
                ("`Fix the bug.`", Some("`Fix the bug.`")),
                ("**Fix the bug.**", Some("**Fix the bug.**")),
                ("```\nFix the bug.\n```", Some("Fix the bug.")),
                ("", None),
                ("   ", None),
            ],
            clean_polished_prompt,
        );
    }

    #[test]
    fn usable_suggestion_matches_the_node_recording() {
        // 由 `suggMod.usableSuggestion` 逐条跑出来。
        assert_cases(
            &[
                ("run the tests", Some("run the tests")),
                ("Run the tests.", Some("Run the tests.")),
                ("Will you run the tests?", None),
                ("Let me run the tests", None),
                ("```\nrun the tests\n```", Some("run the tests")),
                (r#"{"suggestion":"run the tests"}"#, Some("run the tests")),
                ("Suggestion: run the tests", Some("run the tests")),
                ("`run the tests`", Some("run the tests")),
                ("1. run the tests", Some("run the tests")),
                ("**run the tests**", Some("run the tests")),
                ("谢谢", None),
                ("继续", Some("继续")),
                ("好的", None),
                ("Great idea, thanks", None),
                ("/compact", Some("/compact")),
                (r#""run the tests""#, Some("run the tests")),
                ("Here is the rewritten prompt: run the tests", None),
                ("run the tests\nand fix the bug", Some("and fix the bug")),
                ("用户可能想运行测试", None),
                ("接下来", Some("接下来")),
            ],
            usable_suggestion,
        );
    }

    #[test]
    fn serialize_messages_matches_the_node_recording() {
        let messages: Vec<Value> = serde_json::from_str(
            r#"[
              {"role":"user","content":"fix the parser bug"},
              {"role":"assistant","content":"Let me look.","tool_calls":[
                {"id":"call_1","type":"function","function":{"name":"read_file","arguments":"{\"path\":\"src/parser.ts\"}"}}
              ]},
              {"role":"tool","tool_call_id":"call_1","name":"read_file","content":"export const parse = () => {};\n"},
              {"role":"assistant","content":"Fixed the parser bug."},
              {"role":"user","content":"  thanks, now add a regression test for the unicode path  "},
              {"role":"assistant","content":"Added the regression test."}
            ]"#,
        )
        .expect("messages are valid JSON");
        assert_eq!(
            serialize_messages(&messages),
            "USER: fix the parser bug\n\nASSISTANT: Let me look.\n- called read_file({\"path\":\"src/parser.ts\"})\n\n- result(read_file): export const parse = () => {};\n\nASSISTANT: Fixed the parser bug.\n\nUSER: thanks, now add a regression test for the unicode path\n\nASSISTANT: Added the regression test."
        );
    }

    #[test]
    fn failover_reason_only_switches_for_transient_failures() {
        assert_eq!(
            failover_reason(&NetError::Request {
                status: 503,
                body: String::new()
            }),
            Some("server")
        );
        assert_eq!(
            failover_reason(&NetError::Request {
                status: 429,
                body: String::new()
            }),
            Some("rate_limit")
        );
        assert_eq!(
            failover_reason(&NetError::Transport("dns".to_owned())),
            Some("timeout")
        );
        assert_eq!(
            failover_reason(&NetError::Request {
                status: 400,
                body: String::new()
            }),
            None
        );
        assert_eq!(
            failover_reason(&NetError::Request {
                status: 401,
                body: String::new()
            }),
            None
        );
        assert_eq!(failover_reason(&NetError::Aborted), None);
    }
}
