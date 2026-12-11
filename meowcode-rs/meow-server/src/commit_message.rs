//! AI 生成提交信息：素材裁剪、提示词拼装与输出清洗（↔ `src/agent/commit-message.ts`）。
//!
//! 与 `title-generator.ts` 同构：独立小请求、不给工具、不回流 delta、只取最终文本。
//! 这里只放**纯函数**（可以逐字节对着 Node 录制比对），网络与路由在
//! [`routes_git_message`](crate::routes_git_message)。
//!
//! 输出必须是**一条** commit message：首行 subject ≤ 72 字符，空行后可选正文。
//! 模型爱包 ``` 围栏或输出 JSON，[`clean_commit_message`] 全部容忍。

use meow_context::estimate::estimate_tokens;
use meow_context::tool_budget::slice_head_to_tokens;
use serde_json::Value;

use meow_git::CommitContext;

const MAX_PATCH_TOKENS: f64 = 3_000.0;
const MAX_FILE_PATCH_TOKENS: f64 = 800.0;
const MAX_FILES: usize = 20;
const MAX_STAT_LINES: usize = 40;
const MAX_RECENT_SUBJECTS: usize = 10;
const MAX_SUBJECT_CHARS: usize = 72;
const MAX_MESSAGE_CHARS: usize = 2_000;

/// 输出预算。思考型模型会把预算全用在 reasoning 上，正文一个字符都不剩，
/// 所以先给 1,200，失败再用 8,000 重试一次。
pub const COMMIT_MAX_TOKENS: f64 = 1_200.0;
/// 正文为空（或被思考吃光）时的重试预算。
pub const RETRY_MAX_TOKENS: f64 = 8_000.0;

const SYSTEM_PROMPT: &str = "You write ONE git commit message for the staged changes below.
Follow these rules strictly:
1. First line: imperative subject, at most 72 characters, no trailing period.
2. Prefer Conventional Commits style (feat/fix/refactor/docs/test/chore(scope): summary) ONLY if the recent commits show that style; otherwise match their tone and language.
3. Match the language of the recent commit subjects (Chinese repo -> Chinese message).
4. If the change is non-trivial, add a blank line then 1-4 short bullet lines (prefix \"- \").
5. Output the raw message only: no code fences, no JSON, no explanations, no markdown headings.";

const RETRY_SYSTEM_PROMPT: &str = "IMPORTANT: reply with the commit message only. Do not think out loud, do not explain, do not use code fences.";

const NOISE_SUFFIXES: [&str; 4] = [
    "package-lock.json",
    "pnpm-lock.yaml",
    "yarn.lock",
    "Cargo.lock",
];
const NOISE_TAILS: [&str; 5] = [
    "poetry.lock",
    "composer.lock",
    ".lock",
    ".min.js",
    ".min.css",
];

/// `NOISE_PATTERN`：锁文件、构建产物、压缩产物不参与生成。
fn is_noise(file: &str) -> bool {
    let lowered = file.to_ascii_lowercase();
    let basename = lowered.rsplit('/').next().unwrap_or(lowered.as_str());
    if NOISE_SUFFIXES.contains(&basename) {
        return true;
    }
    if lowered.ends_with(".map") || NOISE_TAILS.iter().any(|tail| lowered.ends_with(tail)) {
        return true;
    }
    lowered.starts_with("dist/")
        || lowered.contains("/dist/")
        || lowered.starts_with("build/")
        || lowered.contains("/build/")
        || lowered.starts_with("node_modules/")
        || lowered.contains("/node_modules/")
        || lowered.starts_with("out/")
        || lowered.contains("/out/")
        || lowered.starts_with(".next/")
        || lowered.contains("/.next/")
}

/// 按文件切 patch 并过滤噪音文件；超出预算时逐个截断。
pub fn summarize_patch(patch_text: Option<&str>) -> String {
    let Some(patch_text) = patch_text.filter(|text| !text.is_empty()) else {
        return String::new();
    };
    let mut blocks: Vec<String> = Vec::new();
    let mut current: Vec<&str> = Vec::new();
    for line in patch_text.split('\n') {
        if line.starts_with("diff --git ") {
            if !current.is_empty() {
                blocks.push(current.join("\n"));
            }
            current = vec![line];
            continue;
        }
        if !current.is_empty() {
            current.push(line);
        }
    }
    if !current.is_empty() {
        blocks.push(current.join("\n"));
    }

    let mut kept: Vec<String> = Vec::new();
    let mut used = 0.0f64;
    for block in &blocks {
        if kept.len() >= MAX_FILES {
            break;
        }
        let header = block.split('\n').next().unwrap_or_default();
        let file = strip_diff_header(header);
        if is_noise(&file) {
            continue;
        }
        let trimmed = if estimate_tokens(block, None) > MAX_FILE_PATCH_TOKENS {
            format!(
                "{}\n... [truncated]",
                slice_head_to_tokens(block, MAX_FILE_PATCH_TOKENS)
            )
        } else {
            block.clone()
        };
        let tokens = estimate_tokens(&trimmed, None);
        if used + tokens > MAX_PATCH_TOKENS {
            break;
        }
        kept.push(trimmed);
        used += tokens;
    }
    if kept.is_empty() {
        return String::new();
    }
    let omitted = blocks.len().saturating_sub(kept.len());
    if omitted > 0 {
        format!(
            "{}\n... [{} more file(s) not shown]",
            kept.join("\n"),
            omitted
        )
    } else {
        kept.join("\n")
    }
}

/// `header.replace(/^diff --git a\/.* b\//, "")`。
fn strip_diff_header(header: &str) -> String {
    const PREFIX: &str = "diff --git a/";
    if !header.starts_with(PREFIX) {
        return header.to_owned();
    }
    let rest = &header[PREFIX.len()..];
    // 贪婪 `.*` 取最后一个 ` b/`：文件名里本身可以带空格。
    match rest.rfind(" b/") {
        Some(index) => rest[index + 3..].to_owned(),
        None => header.to_owned(),
    }
}

fn summarize_stat(stat_text: Option<&str>) -> String {
    let Some(stat_text) = stat_text.filter(|text| !text.is_empty()) else {
        return String::new();
    };
    stat_text
        .split('\n')
        .filter(|line| !line.trim().is_empty())
        .filter(|line| !is_noise(line))
        .take(MAX_STAT_LINES)
        .collect::<Vec<_>>()
        .join("\n")
}

/// 拼 user 消息（↔ `buildUserPrompt`）。
pub fn build_user_prompt(context: &CommitContext) -> String {
    let mut sections: Vec<String> = Vec::new();
    let subjects: Vec<&str> = context
        .recent_subjects
        .iter()
        .map(|subject| subject.trim())
        .filter(|subject| !subject.is_empty())
        .take(MAX_RECENT_SUBJECTS)
        .collect();
    if !subjects.is_empty() {
        let lines: Vec<String> = subjects
            .iter()
            .map(|subject| format!("- {subject}"))
            .collect();
        sections.push(format!(
            "Recent commit subjects (newest first):\n{}",
            lines.join("\n")
        ));
    }
    let stat = summarize_stat(Some(&context.stat_text));
    if !stat.is_empty() {
        sections.push(format!("Staged files (git diff --cached --stat):\n{stat}"));
    }
    let patch = summarize_patch(Some(&context.patch_text));
    if !patch.is_empty() {
        sections.push(format!("Staged patch:\n{patch}"));
    }
    if stat.is_empty() && patch.is_empty() {
        sections.push("(No staged diff was provided. Infer a sensible chore message.)".to_owned());
    }
    sections.join("\n\n")
}

/// 拼第一次请求的 messages。
pub fn first_messages(context: &CommitContext) -> Vec<Value> {
    vec![
        serde_json::json!({ "role": "system", "content": SYSTEM_PROMPT }),
        serde_json::json!({ "role": "user", "content": build_user_prompt(context) }),
    ]
}

/// 重试前的 messages：末尾再加一条强约束 system。
pub fn retry_messages(context: &CommitContext) -> Vec<Value> {
    let mut messages = first_messages(context);
    messages.push(serde_json::json!({ "role": "system", "content": RETRY_SYSTEM_PROMPT }));
    messages
}

fn clip_units(text: &str, limit: usize) -> String {
    let mut used = 0usize;
    let mut out = String::new();
    for ch in text.chars() {
        let width = ch.len_utf16();
        if used + width > limit {
            break;
        }
        used += width;
        out.push(ch);
    }
    out
}

/// 剥掉思考块（大小写不敏感）。Node 的正则要求成对：没有闭合标签时原样保留。
fn strip_thinking(text: &str) -> String {
    let opens: [String; 2] = ["<".to_owned() + "think>", "<".to_owned() + "thinking>"];
    let closes: [String; 2] = ["<".to_owned() + "/think>", "<".to_owned() + "/thinking>"];
    let lowered = text.to_ascii_lowercase();
    let mut out = String::new();
    let mut cursor = 0usize;
    loop {
        let open = opens
            .iter()
            .filter_map(|tag| {
                lowered[cursor..]
                    .find(tag.as_str())
                    .map(|index| (cursor + index, tag.len()))
            })
            .min_by_key(|(index, _)| *index);
        let Some((open_at, open_len)) = open else {
            out.push_str(&text[cursor..]);
            break;
        };
        let after_open = open_at + open_len;
        let close = closes
            .iter()
            .filter_map(|tag| {
                lowered[after_open..]
                    .find(tag.as_str())
                    .map(|index| (after_open + index, tag.len()))
            })
            .min_by_key(|(index, _)| *index);
        out.push_str(&text[cursor..open_at]);
        match close {
            Some((close_at, close_len)) => cursor = close_at + close_len,
            None => {
                out.push_str(&text[open_at..]);
                break;
            }
        }
    }
    out
}

/// 围栏：`^```[ \t]*(json|text|gitcommit|markdown)?[ \t]*\n?([\s\S]*?)\n?```$`
fn strip_fence(text: &str) -> Option<String> {
    let rest = text.strip_prefix("```")?;
    let body_start = rest
        .find('\n')
        .map(|index| index + 1)
        .unwrap_or_else(|| rest.len());
    let language = rest[..body_start].trim();
    if !matches!(language, "" | "json" | "text" | "gitcommit" | "markdown") {
        return None;
    }
    let body = &rest[body_start..];
    if !body.ends_with("```") {
        return None;
    }
    Some(body[..body.len() - 3].to_owned())
}

/// 去掉开头的 `Commit message:` / `提交信息：` 之类前缀。
fn strip_label(text: &str) -> String {
    let lowered = text.to_lowercase();
    for label in ["commit message", "message", "提交信息", "提交说明"] {
        if lowered.starts_with(label) {
            let rest = text[label.len()..].trim_start();
            for separator in [':', '：'] {
                if let Some(stripped) = rest.strip_prefix(separator) {
                    return stripped.trim_start().to_owned();
                }
            }
        }
    }
    text.to_owned()
}

/// 清洗模型输出（↔ `cleanCommitMessage`）。
pub fn clean_commit_message(raw: &str) -> Option<String> {
    let mut text = raw.replace("\r\n", "\n").trim().to_owned();
    if text.is_empty() {
        return None;
    }
    text = strip_thinking(&text).trim().to_owned();
    if let Some(fenced) = strip_fence(&text) {
        text = fenced.trim().to_owned();
    }
    if text.starts_with('{') {
        if let Ok(parsed) = serde_json::from_str::<Value>(&text) {
            let candidate = parsed
                .get("message")
                .or_else(|| parsed.get("commit"))
                .or_else(|| parsed.get("subject"))
                .and_then(Value::as_str);
            if let Some(candidate) = candidate {
                text = candidate.trim().to_owned();
            }
        }
    }
    text = strip_label(&text).trim().to_owned();
    if text.is_empty() {
        return None;
    }

    let mut lines = text.split('\n');
    let first = lines.next().unwrap_or_default();
    let rest: Vec<&str> = lines.collect();
    let mut subject = first.trim().to_owned();
    for prefix in ["- ", "* "] {
        if let Some(stripped) = subject.strip_prefix(prefix) {
            subject = stripped.to_owned();
            break;
        }
    }
    if let Some(trimmed) = subject.strip_suffix(['。', '.']) {
        subject = trimmed.to_owned();
    }
    if subject.chars().count() > MAX_SUBJECT_CHARS {
        subject = clip_units(&subject, MAX_SUBJECT_CHARS);
    }
    let subject = subject.trim().to_owned();
    if subject.is_empty() {
        return None;
    }
    let body = rest
        .iter()
        .map(|line| line.trim_end())
        .collect::<Vec<_>>()
        .join("\n")
        .trim_start_matches('\n')
        .trim()
        .to_owned();
    let message = if body.is_empty() {
        subject
    } else {
        format!("{subject}\n\n{body}")
    };
    Some(clip_units(&message, MAX_MESSAGE_CHARS))
}

/// 「空正文 / 被思考吃光」的失败文案（↔ `generateCommitMessage` 末尾的两条 throw）。
pub fn failure_message(model: &str, reason_length: bool, thinking_chars: usize) -> String {
    let model = if model.is_empty() {
        "当前模型"
    } else {
        model
    };
    let thought = if thinking_chars > 0 {
        format!("（本次思考约 {thinking_chars} 字符）")
    } else {
        String::new()
    };
    if reason_length {
        format!(
            "{model} 用 {} token 的预算仍没产出正文{thought}：思考内容占满了输出。请换一个非思考模型，或在设置 → 模型里清空该模型的思考强度后重试。",
            RETRY_MAX_TOKENS as u64
        )
    } else {
        format!("{model} 没有返回可用的提交信息{thought}。请换一个模型重试，或直接手写。")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn context(patch: &str) -> CommitContext {
        CommitContext {
            recent_subjects: vec!["feat: one".to_owned(), "fix: two".to_owned()],
            stat_text: " a.txt | 2 ++\n".to_owned(),
            patch_text: patch.to_owned(),
        }
    }

    #[test]
    fn noise_files_are_dropped_from_the_patch() {
        let patch = concat!(
            "diff --git a/package-lock.json b/package-lock.json\n@@ -1 +1 @@\n-x\n+y\n",
            "diff --git a/src/a.ts b/src/a.ts\n@@ -1 +1 @@\n-a\n+b\n",
            "diff --git a/dist/bundle.js b/dist/bundle.js\n@@ -1 +1 @@\n-a\n+b\n"
        );
        let kept = summarize_patch(Some(patch));
        assert!(kept.contains("src/a.ts"), "kept: {kept}");
        assert!(!kept.contains("package-lock.json"));
        assert!(!kept.contains("dist/bundle.js"));
        assert!(
            kept.ends_with("... [2 more file(s) not shown]"),
            "kept: {kept}"
        );
    }

    #[test]
    fn a_fenced_json_reply_is_unwrapped() {
        let cleaned = clean_commit_message("```json\n{\"message\":\"feat: add thing\"}\n```");
        assert_eq!(cleaned.as_deref(), Some("feat: add thing"));
    }

    #[test]
    fn thinking_blocks_and_labels_are_stripped() {
        let open = "<".to_owned() + "think>";
        let close = "<".to_owned() + "/think>";
        let raw = format!("{open}hmm{close}\n提交信息：fix: bug.");
        let cleaned = clean_commit_message(&raw);
        assert_eq!(cleaned.as_deref(), Some("fix: bug"));
    }

    #[test]
    fn the_subject_is_clipped_to_seventy_two_units() {
        let long = "a".repeat(100);
        let cleaned = clean_commit_message(&long).expect("message");
        assert_eq!(cleaned.chars().count(), 72);
    }

    #[test]
    fn an_empty_staged_diff_still_produces_a_prompt() {
        let empty = CommitContext::default();
        let prompt = build_user_prompt(&empty);
        assert_eq!(
            prompt,
            "(No staged diff was provided. Infer a sensible chore message.)"
        );
    }

    #[test]
    fn the_user_prompt_lists_subjects_then_stat_then_patch() {
        let prompt = build_user_prompt(&context(
            "diff --git a/src/a.ts b/src/a.ts\n@@ -1 +1 @@\n-a\n+b\n",
        ));
        assert!(
            prompt.starts_with("Recent commit subjects (newest first):\n- feat: one\n- fix: two")
        );
        assert!(prompt.contains("Staged files (git diff --cached --stat):\n a.txt | 2 ++"));
        assert!(prompt.contains("Staged patch:\ndiff --git a/src/a.ts b/src/a.ts"));
    }
}
