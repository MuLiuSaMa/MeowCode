//! 回合后记忆蒸馏（↔ Node `src/agent/memory-extraction.ts`）。
//!
//! 每个正常完成的回合结束后，把游标以来的对话增量交给一次独立的小请求，产出结构化的
//! 记忆写/删操作，落盘到两层记忆目录（`<home>/.meowcode/memory` 与
//! `<workspace>/.meowcode/memory`）。产出经白名单清洗；请求本身不带工具。

use std::path::Path;
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use meow_context::estimate::estimate_tokens;
use meow_protocol::TokenUsage;
use meow_providers::model_request::{BuildOptions, build_stream_request};
use meow_providers::net::{Client, Protocol, RetryOptions, SendOptions, SseOptions};
use meow_store::memory::{
    MemoryScope, delete_memory, is_valid_memory_name, list_memories, memory_dir_for,
    parse_memory_file, read_memory, write_memory_file,
};
use regex::Regex;
use serde_json::Value;

// ---- 预算 ----

const MAX_TRANSCRIPT_TOKENS: f64 = 8_000.0;
/// 每 3 个完成回合蒸馏一次；单回合增量很大时提前触发。
pub const MEMORY_DISTILL_TURN_INTERVAL: u32 = 3;
pub const MEMORY_DISTILL_MIN_TOKENS: f64 = 4_000.0;

pub fn should_extract_memory(pending_turns: u32, transcript_tokens: f64) -> bool {
    pending_turns >= MEMORY_DISTILL_TURN_INTERVAL || transcript_tokens >= MEMORY_DISTILL_MIN_TOKENS
}

const MAX_USER_CHARS: usize = 4_000;
const MAX_ASSISTANT_CHARS: usize = 2_000;
const MAX_TOOL_ARGS_CHARS: usize = 200;
const MAX_TOOL_RESULT_CHARS: usize = 300;
/// 单次蒸馏最多落多少条操作。
const MAX_OPS: usize = 8;
const MAX_DESCRIPTION_CHARS: usize = 200;
const MAX_CONTENT_CHARS: usize = 4_000;
const EXTRACTION_MAX_TOKENS: f64 = 2_500.0;
const RETRY_MAX_TOKENS: f64 = 8_000.0;
const EXTRACTION_TIMEOUT_MS: u64 = 120_000;

// ---- 蒸馏操作 ----

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MemoryOp {
    Write {
        scope: MemoryScope,
        name: String,
        description: String,
        content: String,
        kind: Option<String>,
    },
    Delete {
        scope: MemoryScope,
        name: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryManifestEntry {
    pub scope: MemoryScope,
    pub name: String,
    pub description: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MemoryApplyResult {
    /// 新建的条目（覆盖前不存在）。
    pub written: Vec<String>,
    /// 更新的条目（覆盖前已存在）。
    pub updated: Vec<String>,
    /// 实际删掉的条目。
    pub deleted: Vec<String>,
}

fn clip_utf16(text: &str, max: usize) -> String {
    let trimmed = text.trim();
    if trimmed.encode_utf16().count() > max {
        let mut units = 0usize;
        let mut end = trimmed.len();
        for (index, ch) in trimmed.char_indices() {
            let width = ch.len_utf16();
            if units + width > max {
                end = index;
                break;
            }
            units += width;
        }
        format!("{}…", &trimmed[..end])
    } else {
        trimmed.to_owned()
    }
}

// ---- 会话增量序列化 ----

/// 合成前缀的用户消息（请求级注入，如 `[memory]` 通知）不进蒸馏素材，防自喂养循环。
fn is_synthetic_user_message(text: &str) -> bool {
    text.starts_with("[memory]") || text.starts_with("[workflow]")
}

fn content_text(message: &Value) -> Option<&str> {
    message.get("content").and_then(Value::as_str)
}

fn tool_call_label(call: &Value) -> String {
    let function = call.get("function").unwrap_or(&Value::Null);
    let name = function
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
        .unwrap_or("tool");
    let arguments = function
        .get("arguments")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let args = clip_utf16(arguments, MAX_TOOL_ARGS_CHARS);
    if args.is_empty() {
        format!("{name}()")
    } else {
        format!("{name}({args})")
    }
}

/// 把游标之后的消息序列化成带角色标注的纯文本（超预算从最旧开始丢，保最新对话）。
pub fn serialize_messages(messages: &[Value]) -> String {
    let mut blocks: Vec<String> = Vec::new();
    let mut used = 0.0f64;
    for message in messages.iter().rev() {
        let role = message.get("role").and_then(Value::as_str).unwrap_or("");
        let mut lines: Vec<String> = Vec::new();
        match role {
            "user" => {
                let Some(content) = content_text(message) else {
                    continue;
                };
                let trimmed = content.trim();
                if trimmed.is_empty() || is_synthetic_user_message(trimmed) {
                    continue;
                }
                lines.push(format!("USER: {}", clip_utf16(content, MAX_USER_CHARS)));
            }
            "assistant" => {
                if let Some(content) = content_text(message) {
                    if !content.trim().is_empty() {
                        lines.push(format!(
                            "ASSISTANT: {}",
                            clip_utf16(content, MAX_ASSISTANT_CHARS)
                        ));
                    }
                }
                for call in message
                    .get("tool_calls")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    lines.push(format!("- called {}", tool_call_label(call)));
                }
                if lines.is_empty() {
                    continue;
                }
            }
            "tool" => {
                let name = message
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|name| !name.is_empty())
                    .unwrap_or("tool");
                let content = content_text(message).unwrap_or_default();
                lines.push(format!(
                    "- result({name}): {}",
                    clip_utf16(content, MAX_TOOL_RESULT_CHARS)
                ));
            }
            _ => continue,
        }
        let block = lines.join("\n");
        if used + estimate_tokens(&block, None) > MAX_TRANSCRIPT_TOKENS {
            break;
        }
        blocks.insert(0, block);
        used += estimate_tokens(&blocks[0], None) + 2.0;
    }
    blocks.join("\n\n")
}

// ---- 提示词 ----

const EXTRACTION_SYSTEM_PROMPT: &str = r#"You are the memory extraction pass for a coding agent. Analyze the conversation excerpt below and decide what is worth keeping in long-term memory.
Reply with ONLY a JSON object: {"ops": [...]} — no prose, no code fences.
Each op is one of:
- {"op":"write","scope":"user"|"project","name":"kebab-case-slug","type":"user"|"feedback"|"project"|"reference","description":"one line","content":"the fact, self-contained"}
- {"op":"delete","scope":"user"|"project","name":"existing-slug"} (only for entries listed as existing that are wrong or outdated)
Use {"ops":[]} when nothing is worth saving. Do not invent entries to justify the call.

What to save (one fact per file):
- user: who the user is — role, expertise, preferences, workflows.
- feedback: corrections ("don't do X") and quiet confirmations (an unusual approach the user accepted without pushback); include why.
- project: decisions, goals and constraints not derivable from the code or git history; convert relative dates to absolute.
- reference: external resources (URLs, dashboards, tickets) and their purpose.

What NOT to save: code structure, file paths, debugging recipes, anything the repo or git history already records, ephemeral task details, secrets.
Check the existing-entries list first: update an existing entry (same name) instead of creating a duplicate.
Scope: "user" for facts that apply across projects, "project" for facts specific to this workspace.
content must be self-contained and concise — a future session reads it without this conversation."#;

pub fn build_extraction_user_prompt(
    transcript: &str,
    manifest: &[MemoryManifestEntry],
    today: &str,
) -> String {
    let mut sections: Vec<String> = vec![format!("Today's date: {today}")];
    if manifest.is_empty() {
        sections.push("Existing memory entries: none yet.".to_owned());
    } else {
        let lines = manifest
            .iter()
            .map(|entry| {
                let scope = entry.scope.as_str();
                if entry.description.is_empty() {
                    format!("- [{scope}] {}", entry.name)
                } else {
                    format!("- [{scope}] {} — {}", entry.name, entry.description)
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        sections.push(format!(
            "Existing memory entries (update these instead of duplicating):\n{lines}"
        ));
    }
    sections.push(format!(
        "Conversation since the last extraction:\n\n{transcript}"
    ));
    sections.join("\n\n")
}

// ---- 产出清洗 ----

fn think_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| {
        Regex::new(r"(?is)<think(?:ing)?>.*?</think(?:ing)?>").expect("think regex")
    })
}

fn fenced_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| {
        Regex::new(r"(?is)^```[ \t]*(?:json)?[ \t]*\r?\n?(.*?)\r?\n?```$").expect("fenced regex")
    })
}

fn clip_op_string(value: Option<&Value>, max: usize) -> String {
    value
        .and_then(Value::as_str)
        .map(|text| clip_utf16(text, max))
        .unwrap_or_default()
}

/// 清洗模型产出：剥思考块与围栏 → JSON.parse → 逐条白名单校验。
pub fn clean_extraction_ops(raw: &str) -> Vec<MemoryOp> {
    let normalized = raw.replace("\r\n", "\n");
    let mut text = normalized.trim().to_owned();
    if text.is_empty() {
        return Vec::new();
    }
    text = think_regex().replace_all(&text, "").trim().to_owned();
    if let Some(captures) = fenced_regex().captures(&text) {
        if let Some(inner) = captures.get(1) {
            text = inner.as_str().trim().to_owned();
        }
    }
    let Ok(parsed) = serde_json::from_str::<Value>(&text) else {
        return Vec::new();
    };
    let list: Vec<Value> = if let Some(array) = parsed.as_array() {
        array.clone()
    } else if let Some(array) = parsed.get("ops").and_then(Value::as_array) {
        array.clone()
    } else {
        Vec::new()
    };
    let mut ops = Vec::new();
    for item in list {
        let Some(record) = item.as_object() else {
            continue;
        };
        let scope = match record.get("scope").and_then(Value::as_str) {
            Some("user") => MemoryScope::User,
            Some("project") => MemoryScope::Project,
            _ => continue,
        };
        let name = record
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default();
        if !is_valid_memory_name(name) {
            continue;
        }
        match record.get("op").and_then(Value::as_str) {
            Some("delete") => ops.push(MemoryOp::Delete {
                scope,
                name: name.to_owned(),
            }),
            Some("write") => {
                let content = clip_op_string(record.get("content"), MAX_CONTENT_CHARS);
                if content.is_empty() {
                    continue;
                }
                let description = clip_op_string(record.get("description"), MAX_DESCRIPTION_CHARS);
                let description = if description.is_empty() {
                    name.to_owned()
                } else {
                    description
                };
                let kind = record
                    .get("type")
                    .and_then(Value::as_str)
                    .filter(|kind| matches!(*kind, "user" | "feedback" | "project" | "reference"))
                    .map(str::to_owned);
                ops.push(MemoryOp::Write {
                    scope,
                    name: name.to_owned(),
                    description,
                    content,
                    kind,
                });
            }
            _ => {}
        }
        if ops.len() >= MAX_OPS {
            break;
        }
    }
    ops
}

// ---- 模型调用 ----

fn utility_provider(provider: &Value, max_tokens: f64) -> Value {
    let mut capped = provider.clone();
    if let Some(object) = capped.as_object_mut() {
        object.insert(
            "maxTokens".to_owned(),
            Value::Number(serde_json::Number::from(max_tokens as u64)),
        );
        object.remove("reasoningEffort");
        object.remove("thinkingBudget");
    }
    capped
}

/// 用辅助通道生成蒸馏操作。两次尝试：低预算失败（思考占满正文）再用高预算。
pub async fn generate_memory_ops(
    client: &Client,
    provider: &Value,
    transcript: &str,
    manifest: &[MemoryManifestEntry],
    today: &str,
    on_usage: &mut dyn FnMut(&TokenUsage),
) -> Result<Vec<MemoryOp>, String> {
    let base_messages = vec![
        serde_json::json!({ "role": "system", "content": EXTRACTION_SYSTEM_PROMPT }),
        serde_json::json!({
            "role": "user",
            "content": build_extraction_user_prompt(transcript, manifest, today),
        }),
    ];
    let attempts: [(f64, Option<&str>); 2] = [
        (EXTRACTION_MAX_TOKENS, None),
        (
            RETRY_MAX_TOKENS,
            Some(
                "IMPORTANT: reply with the JSON object only. Do not think out loud, do not explain, do not use code fences.",
            ),
        ),
    ];
    for (max_tokens, extra_system) in attempts {
        let messages = match extra_system {
            Some(extra) => {
                let mut messages = base_messages.clone();
                messages.push(serde_json::json!({ "role": "system", "content": extra }));
                messages
            }
            None => base_messages.clone(),
        };
        let capped = utility_provider(provider, max_tokens);
        let request = build_stream_request(&capped, &messages, &[], &BuildOptions::default());
        let protocol = Protocol::parse(capped.get("protocol").and_then(Value::as_str));
        let send = SendOptions {
            retry: RetryOptions {
                attempts: 1,
                timeout_ms: EXTRACTION_TIMEOUT_MS,
                ..Default::default()
            },
            cancel: None,
            sse: SseOptions::default(),
        };
        let outcome = client
            .stream_model(&request, protocol, false, &send, &mut |_frame| true)
            .await
            .map_err(|error| error.to_string())?;
        if let Some(usage) = &outcome.usage {
            on_usage(usage);
        }
        let ops = clean_extraction_ops(outcome.message.content.as_deref().unwrap_or(""));
        if outcome.finish_reason.as_deref() != Some("length") || !ops.is_empty() {
            return Ok(ops);
        }
    }
    Ok(Vec::new())
}

// ---- 落盘 ----

pub fn today_utc() -> String {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs() as i64)
        .unwrap_or_default();
    let days = seconds.div_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { year + 1 } else { year };
    format!("{year:04}-{month:02}-{day:02}")
}

fn single_line_description(description: &str) -> String {
    let folded = description.split_whitespace().collect::<Vec<_>>().join(" ");
    clip_utf16_no_ellipsis(&folded, 200)
}

fn clip_utf16_no_ellipsis(text: &str, max: usize) -> String {
    let trimmed = text.trim();
    if trimmed.encode_utf16().count() <= max {
        return trimmed.to_owned();
    }
    let mut units = 0usize;
    let mut end = trimmed.len();
    for (index, ch) in trimmed.char_indices() {
        let width = ch.len_utf16();
        if units + width > max {
            end = index;
            break;
        }
        units += width;
    }
    trimmed[..end].to_owned()
}

fn save_memory(
    dir: &Path,
    name: &str,
    description: &str,
    content: &str,
    kind: Option<&str>,
) -> std::io::Result<bool> {
    let existing = read_memory(dir, name);
    let existed = existing.is_some();
    let created = existing
        .as_ref()
        .and_then(|record| record.created.clone())
        .unwrap_or_else(today_utc);
    let description = single_line_description(description);
    let previous = existing
        .as_ref()
        .and_then(|record| parse_memory_file(&record.raw).kind);
    let kind = kind.map(str::to_owned).or(previous);
    let mut header: Vec<String> = vec!["---".to_owned()];
    if !description.is_empty() {
        header.push(format!("description: {description}"));
    }
    if let Some(kind) = kind {
        header.push(format!("type: {kind}"));
    }
    header.push(format!("created: {created}"));
    header.push("---".to_owned());
    header.push(String::new());
    let body = content.trim_end_matches([' ', '\t', '\n', '\r', '\u{000b}', '\u{000c}']);
    let raw = format!("{}{body}\n", header.join("\n"));
    write_memory_file(dir, name, &raw)?;
    Ok(existed)
}

/// 把校验过的操作写入两层记忆目录。
pub fn apply_memory_ops(ops: &[MemoryOp], workspace: &Path, home_dir: &Path) -> MemoryApplyResult {
    let mut result = MemoryApplyResult::default();
    for op in ops {
        match op {
            MemoryOp::Write {
                scope,
                name,
                description,
                content,
                kind,
            } => {
                let dir = memory_dir_for(*scope, workspace, home_dir);
                if let Ok(existed) = save_memory(&dir, name, description, content, kind.as_deref())
                {
                    let label = format!("{name} ({})", scope.as_str());
                    if existed {
                        result.updated.push(label);
                    } else {
                        result.written.push(label);
                    }
                }
            }
            MemoryOp::Delete { scope, name } => {
                let dir = memory_dir_for(*scope, workspace, home_dir);
                if matches!(delete_memory(&dir, name), Ok(true)) {
                    result.deleted.push(format!("{name} ({})", scope.as_str()));
                }
            }
        }
    }
    result
}

// ---- 触发门槛与通知文案 ----

/// 游标之后模型直接写过/删过记忆时跳过蒸馏。
pub fn wrote_memory_directly(messages: &[Value], since_index: i64) -> bool {
    let start = since_index.max(0) as usize;
    for message in messages.iter().skip(start) {
        if message.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        for call in message
            .get("tool_calls")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let name = call
                .get("function")
                .and_then(|function| function.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if name == "memory_write" || name == "memory_delete" {
                return true;
            }
        }
    }
    false
}

/// 游标之后是否出现了新的真实用户消息（合成前缀不算）。
pub fn has_new_user_message(messages: &[Value], since_index: i64) -> bool {
    let start = since_index.max(0) as usize;
    for message in messages.iter().skip(start) {
        if message.get("role").and_then(Value::as_str) != Some("user") {
            continue;
        }
        let Some(content) = content_text(message) else {
            continue;
        };
        let trimmed = content.trim();
        if trimmed.is_empty() || is_synthetic_user_message(trimmed) {
            continue;
        }
        return true;
    }
    false
}

/// 最后一条真实用户消息的下标（没有则 -1）。
pub fn last_real_user_message_index(messages: &[Value]) -> i64 {
    for (index, message) in messages.iter().enumerate().rev() {
        if message.get("role").and_then(Value::as_str) != Some("user") {
            continue;
        }
        let Some(content) = content_text(message) else {
            continue;
        };
        let trimmed = content.trim();
        if trimmed.is_empty() || is_synthetic_user_message(trimmed) {
            continue;
        }
        return index as i64;
    }
    -1
}

pub fn format_memory_notice(result: &MemoryApplyResult) -> Option<String> {
    let mut lines: Vec<String> = Vec::new();
    if !result.written.is_empty() {
        lines.push(format!("wrote {}", result.written.join(", ")));
    }
    if !result.updated.is_empty() {
        lines.push(format!("updated {}", result.updated.join(", ")));
    }
    if !result.deleted.is_empty() {
        lines.push(format!("deleted {}", result.deleted.join(", ")));
    }
    if lines.is_empty() {
        return None;
    }
    Some(format!(
        "[memory] Background memory extraction updated your memory directory: {}. The Memory index in your system instructions is now stale — use memory_read(scope, name) for current contents. Do not narrate this notice to the user.",
        lines.join("; ")
    ))
}

/// 汇总两层现有记忆（user 在前、project 在后）。
pub fn collect_manifest(workspace: &Path, home_dir: &Path) -> Vec<MemoryManifestEntry> {
    let mut manifest = Vec::new();
    for scope in [MemoryScope::User, MemoryScope::Project] {
        let dir = memory_dir_for(scope, workspace, home_dir);
        for entry in list_memories(&dir) {
            manifest.push(MemoryManifestEntry {
                scope,
                name: entry.name,
                description: entry.description,
            });
        }
    }
    manifest
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn threshold_matches_node() {
        assert!(!should_extract_memory(2, 3_999.0));
        assert!(should_extract_memory(3, 10.0));
        assert!(should_extract_memory(1, 4_000.0));
    }

    #[test]
    fn serialize_messages_skips_synthetic_and_keeps_latest() {
        let messages = vec![
            json!({ "role": "user", "content": "[memory] notice" }),
            json!({ "role": "user", "content": "remember this preference" }),
            json!({
                "role": "assistant",
                "content": "Sure.",
                "tool_calls": [{
                    "id": "c1",
                    "function": { "name": "read_file", "arguments": "{\"path\":\"a.txt\"}" }
                }],
            }),
            json!({ "role": "tool", "name": "read_file", "content": "file body" }),
        ];
        let transcript = serialize_messages(&messages);
        assert!(!transcript.contains("[memory] notice"), "{transcript}");
        assert!(transcript.contains("USER: remember this preference"));
        assert!(transcript.contains("ASSISTANT: Sure."));
        assert!(transcript.contains("- called read_file({\"path\":\"a.txt\"})"));
        assert!(transcript.contains("- result(read_file): file body"));
        assert_eq!(
            serialize_messages(&[json!({ "role": "user", "content": "   " })]),
            ""
        );
    }

    #[test]
    fn clean_ops_enforces_whitelist_and_limits() {
        let raw = r#"<think>plan</think>
```json
{"ops":[
  {"op":"write","scope":"user","name":"Pref One","description":"d","content":"c"},
  {"op":"write","scope":"user","name":"pref-one","description":"  ","content":"  x  "},
  {"op":"write","scope":"project","name":"bad_name","content":"c"},
  {"op":"write","scope":"project","name":"no-content","content":"   "},
  {"op":"write","scope":"project","name":"typed","type":"feedback","description":"one line","content":"fact"},
  {"op":"delete","scope":"user","name":"old-entry"},
  {"op":"write","scope":"global","name":"ignored","content":"c"}
]}
```"#;
        let ops = clean_extraction_ops(raw);
        assert_eq!(ops.len(), 3, "{ops:?}");
        assert_eq!(
            ops[0],
            MemoryOp::Write {
                scope: MemoryScope::User,
                name: "pref-one".to_owned(),
                description: "pref-one".to_owned(),
                content: "x".to_owned(),
                kind: None,
            }
        );
        assert!(matches!(
            &ops[1],
            MemoryOp::Write { name, kind: Some(kind), .. } if name == "typed" && kind == "feedback"
        ));
        assert_eq!(
            ops[2],
            MemoryOp::Delete {
                scope: MemoryScope::User,
                name: "old-entry".to_owned(),
            }
        );
    }

    #[test]
    fn apply_ops_writes_updates_deletes_and_formats_notice() {
        let root =
            std::env::temp_dir().join(format!("meow-memory-extraction-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let workspace = root.join("workspace");
        let home = root.join("home");
        let ops = vec![
            MemoryOp::Write {
                scope: MemoryScope::User,
                name: "pref-one".to_owned(),
                description: "prefers tabs".to_owned(),
                content: "Use tabs.".to_owned(),
                kind: Some("user".to_owned()),
            },
            MemoryOp::Write {
                scope: MemoryScope::Project,
                name: "proj-rule".to_owned(),
                description: "project rule".to_owned(),
                content: "Always test.".to_owned(),
                kind: None,
            },
        ];
        let first = apply_memory_ops(&ops, &workspace, &home);
        assert_eq!(first.written.len(), 2);
        assert!(first.updated.is_empty());
        let notice = format_memory_notice(&first).expect("notice");
        assert!(notice.starts_with("[memory] Background memory extraction updated"));
        assert!(notice.contains("wrote pref-one (user), proj-rule (project)"));

        let updated = apply_memory_ops(&ops[..1], &workspace, &home);
        assert_eq!(updated.updated, vec!["pref-one (user)".to_owned()]);
        let deleted = apply_memory_ops(
            &[MemoryOp::Delete {
                scope: MemoryScope::Project,
                name: "proj-rule".to_owned(),
            }],
            &workspace,
            &home,
        );
        assert_eq!(deleted.deleted, vec!["proj-rule (project)".to_owned()]);
        assert!(format_memory_notice(&MemoryApplyResult::default()).is_none());
        let _ = std::fs::remove_dir_all(&root);
    }
}
