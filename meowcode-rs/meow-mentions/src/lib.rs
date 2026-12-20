//! @文件提及与附件引用解析（对齐 `src/agent/file-mentions.ts` 的纯解析部分）。
//!
//! 只含不碰文件系统的那一半：`mentionPathKey` / `extractFileMentions` /
//! `extractAttachmentPaths` / `collectAttachmentRoots` / `stripReferenceHeader` /
//! `referenceLabel` / `mentionTokenBudget` / `collectInjectedPaths`。
//! `buildFileMentionContext`（要读文件、PDF 与目录树）留给注入执行器批次。
//!
//! 正则按 JS 语义翻译：JS 的 `\s` 含 U+FEFF、不含 U+0085，Rust 的 Unicode `\s` 正好相反，
//! 所以这里写成显式字符类，不图省事用 `\s`。

use std::collections::HashSet;

use regex::Regex;
use serde_json::Value;

/// 平台参数：Node 里是 `process.platform`，这里显式传（契约只录了 win32 一侧）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Platform {
    Win32,
    Posix,
}

/// 附件引用行前缀（与 `desktop/src/user-references.ts` 同格式）。
pub const ATTACHMENT_PREFIX: &str = "【附件】";

/// JS 的 `\s`：含 U+0020 与 U+FEFF、不含 U+0085。
const JS_SPACE: &str = r"\f\n\r\t\x0B\x20\u{a0}\u{1680}\u{2000}-\u{200a}\u{2028}\u{2029}\u{202f}\u{205f}\u{3000}\u{feff}";

/// `@路径` 或 `@"带空格的路径"`；只在词首匹配，避免把邮箱当成文件引用。
fn mention_pattern() -> Regex {
    Regex::new(&format!(
        r#"(?:^|[{JS_SPACE}(（,，;；、。])@(?:"([^"]+)"|([^{JS_SPACE}@，。；：、！？"'()（）\[\]{{}}<>]+))"#
    ))
    .expect("mention pattern must compile")
}

/// `^【附件】(.*?) · (.+)$`
fn attachment_line() -> Regex {
    Regex::new(r"^【附件】(.*?) · (.+)$").expect("attachment line pattern must compile")
}

/// `\{"path":"((?:[^"\\]|\\.)*)"\}`
fn injected_path_pattern() -> Regex {
    Regex::new(r#"\{"path":"((?:[^"\\]|\\.)*)"\}"#).expect("injected path pattern must compile")
}

fn skill_line() -> Regex {
    Regex::new(r"^【技能引用】(.+?) · [^\n·]+$").expect("skill line pattern must compile")
}

fn plugin_line() -> Regex {
    Regex::new(r"^【插件(?:引用|命令)】(.+?)(?: · |$)").expect("plugin line pattern must compile")
}

/// 首部引用块的四种行前缀。
const REFERENCE_PREFIXES: [&str; 4] = [
    ATTACHMENT_PREFIX,
    "【技能引用】",
    "【插件引用】",
    "【插件命令】",
];

/// 绝对路径比较键：统一分隔符，Windows 上忽略大小写。
pub fn mention_path_key(absolute_path: &str, platform: Platform) -> String {
    let slashed = absolute_path.replace('\\', "/");
    match platform {
        Platform::Win32 => slashed.to_lowercase(),
        Platform::Posix => slashed,
    }
}

/// `@` 提及的路径（按首次出现去重）。
pub fn extract_file_mentions(text: &str) -> Vec<String> {
    let pattern = mention_pattern();
    let mut found: Vec<String> = Vec::new();
    for captures in pattern.captures_iter(text) {
        let quoted = captures.get(1).map(|value| value.as_str());
        let raw = quoted
            .or_else(|| captures.get(2).map(|value| value.as_str()))
            .unwrap_or("");
        // 裸路径可能被句尾标点粘住；引号里的路径保持原样
        let value = match quoted {
            Some(_) => raw.trim(),
            None => strip_trailing_punctuation(raw).trim(),
        };
        if value.is_empty() || found.iter().any(|item| item == value) {
            continue;
        }
        found.push(value.to_owned());
    }
    found
}

/// `raw.replace(/[,;:!?]+$/, "")`
fn strip_trailing_punctuation(raw: &str) -> &str {
    raw.trim_end_matches([',', ';', ':', '!', '?'])
}

/// 首部块（空行之前）里的附件行 → 绝对路径；正文里手打的 `【附件】` 不算。
pub fn extract_attachment_paths(text: &str) -> Vec<String> {
    let trimmed = text.trim_start();
    let head = match trimmed.find("\n\n") {
        Some(index) => &trimmed[..index],
        None => trimmed,
    };
    if !head.contains(ATTACHMENT_PREFIX) {
        return Vec::new();
    }
    let line_pattern = attachment_line();
    let mut paths: Vec<String> = Vec::new();
    for line in head.split('\n') {
        let Some(captures) = line_pattern.captures(line.trim()) else {
            continue;
        };
        let value = captures
            .get(2)
            .map(|value| value.as_str().trim())
            .unwrap_or("");
        if value.is_empty() || paths.iter().any(|item| item == value) {
            continue;
        }
        paths.push(value.to_owned());
    }
    paths
}

/// 历史消息里显式附加过的路径 → 只读工具的可读根（按 `mentionPathKey` 去重）。
pub fn collect_attachment_roots(messages: &[Value], platform: Platform) -> Vec<String> {
    let mut roots: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for message in messages {
        if message.get("role").and_then(Value::as_str) != Some("user") {
            continue;
        }
        let Some(content) = message.get("content").and_then(Value::as_str) else {
            continue;
        };
        for value in extract_attachment_paths(content) {
            if !is_absolute(&value, platform) {
                continue;
            }
            let resolved = resolve_absolute(&value, platform);
            let key = mention_path_key(&resolved, platform);
            if !seen.insert(key) {
                continue;
            }
            roots.push(resolved);
        }
    }
    roots
}

/// `path.isAbsolute`（导出给注入执行器用）。
pub fn is_absolute_path(value: &str, platform: Platform) -> bool {
    is_absolute(value, platform)
}

/// `path.isAbsolute`
fn is_absolute(value: &str, platform: Platform) -> bool {
    match platform {
        Platform::Posix => value.starts_with('/'),
        Platform::Win32 => {
            let bytes = value.as_bytes();
            if bytes.len() >= 3
                && bytes[0].is_ascii_alphabetic()
                && bytes[1] == b':'
                && matches!(bytes[2], b'\\' | b'/')
            {
                return true;
            }
            // UNC：两个前导分隔符
            if bytes.len() >= 2
                && matches!(bytes[0], b'\\' | b'/')
                && matches!(bytes[1], b'\\' | b'/')
            {
                return true;
            }
            false
        }
    }
}

/// `path.resolve`：输入已保证是绝对路径，只做分隔符归一与 `.` / `..` 折叠。
///
/// 相对路径与「无盘符的根相对路径」在 Node 里会退到 `process.cwd()`，跨机器不可复现，
/// 契约里不覆盖（调用方保证绝对路径）。
fn resolve_absolute(value: &str, platform: Platform) -> String {
    let (prefix, rest) = match platform {
        Platform::Posix => ("/".to_owned(), value),
        Platform::Win32 => {
            let bytes = value.as_bytes();
            if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
                (format!("{}:\\", value[..1].to_uppercase()), &value[2..])
            } else if bytes.len() >= 2
                && matches!(bytes[0], b'\\' | b'/')
                && matches!(bytes[1], b'\\' | b'/')
            {
                // UNC：\\server\share
                let mut parts = value[2..]
                    .split(['\\', '/'])
                    .filter(|part| !part.is_empty());
                let server = parts.next().unwrap_or("");
                let share = parts.next().unwrap_or("");
                (
                    format!("\\\\{server}\\{share}"),
                    &value[2 + server.len() + 1 + share.len()..],
                )
            } else {
                ("\\".to_owned(), value)
            }
        }
    };
    let separator = match platform {
        Platform::Posix => '/',
        Platform::Win32 => '\\',
    };
    let mut segments: Vec<&str> = Vec::new();
    for segment in rest.split(['\\', '/']) {
        match segment {
            "" | "." => {}
            ".." => {
                segments.pop();
            }
            other => segments.push(other),
        }
    }
    if segments.is_empty() {
        return prefix;
    }
    let body = segments.join(&separator.to_string());
    if prefix.ends_with(separator) {
        format!("{prefix}{body}")
    } else {
        format!("{prefix}{separator}{body}")
    }
}

struct ReferenceHead {
    head: String,
    body: String,
}

/// 首部块是否整体由引用行组成；正文里偶然出现类似行不算。
fn head_is_references(text: &str) -> Option<ReferenceHead> {
    let trimmed = text.trim_start();
    let blank = trimmed.find("\n\n");
    let head = match blank {
        Some(index) => &trimmed[..index],
        None => trimmed,
    };
    let lines: Vec<&str> = head.split('\n').filter(|line| !line.is_empty()).collect();
    if lines.is_empty() {
        return None;
    }
    if !lines.iter().all(|line| {
        REFERENCE_PREFIXES
            .iter()
            .any(|prefix| line.starts_with(prefix))
    }) {
        return None;
    }
    let body = match blank {
        Some(index) => trimmed[index + 2..].trim().to_owned(),
        None => String::new(),
    };
    Some(ReferenceHead {
        head: head.to_owned(),
        body,
    })
}

/// 首部引用块（空行之前）里任一行以 `【技能引用】` 开头：该回合按完全访问执行。
pub fn has_skill_reference(text: &str) -> bool {
    const SKILL_REFERENCE_PREFIX: &str = "【技能引用】";
    let trimmed = text.trim_start();
    if !trimmed.starts_with('【') {
        return false;
    }
    let head = trimmed.split("\n\n").next().unwrap_or(trimmed);
    head.lines()
        .any(|line| line.starts_with(SKILL_REFERENCE_PREFIX))
}

/// 去掉首部引用块，返回用户真正写下的正文（可能为空）。
pub fn strip_reference_header(text: &str) -> String {
    match head_is_references(text) {
        Some(parsed) => parsed.body,
        None => text.trim().to_owned(),
    }
}

/// 引用块的简短标签（`附件：a.ts、b.pdf · 技能：x`）。
pub fn reference_label(text: &str) -> String {
    let Some(parsed) = head_is_references(text) else {
        return String::new();
    };
    let attachment = attachment_line();
    let skill = skill_line();
    let plugin = plugin_line();
    let mut groups: [(&str, Vec<String>); 3] = [
        ("附件", Vec::new()),
        ("技能", Vec::new()),
        ("插件", Vec::new()),
    ];
    for line in parsed.head.split('\n') {
        let line = line.trim();
        if let Some(captures) = attachment.captures(line) {
            let name = captures
                .get(1)
                .map(|value| value.as_str().trim().trim_end_matches('/'))
                .unwrap_or("");
            let fallback = captures
                .get(2)
                .map(|value| value.as_str().trim())
                .unwrap_or("");
            groups[0].1.push(if name.is_empty() {
                fallback.to_owned()
            } else {
                name.to_owned()
            });
            continue;
        }
        if let Some(captures) = skill.captures(line) {
            groups[1].1.push(
                captures
                    .get(1)
                    .map(|value| value.as_str().trim())
                    .unwrap_or("")
                    .to_owned(),
            );
            continue;
        }
        if let Some(captures) = plugin.captures(line) {
            groups[2].1.push(
                captures
                    .get(1)
                    .map(|value| value.as_str().trim())
                    .unwrap_or("")
                    .to_owned(),
            );
        }
    }
    groups
        .iter()
        .filter(|(_, names)| !names.is_empty())
        .map(|(label, names)| format!("{label}：{}", names.join("、")))
        .collect::<Vec<_>>()
        .join(" · ")
}

/// 单轮 @ 注入的 token 预算：跟随上下文窗口，夹在 [2k, 12k]。
pub fn mention_token_budget(context_window: Option<f64>) -> f64 {
    const DEFAULT_TOKEN_BUDGET: f64 = 8_000.0;
    let Some(window) = context_window else {
        return DEFAULT_TOKEN_BUDGET;
    };
    // `!contextWindow || contextWindow <= 0`：0 / NaN / 负数都回落默认
    if window == 0.0 || window.is_nan() || window <= 0.0 {
        return DEFAULT_TOKEN_BUDGET;
    }
    let rounded = (window * 0.05 + 0.5).floor();
    // window 已排除 NaN / 非正数，rounded 必为有限值，clamp 不会 panic
    rounded.clamp(2_000.0, 12_000.0)
}

/// 历史消息里已注入过的路径（供同会话去重）。
pub fn collect_injected_paths(messages: &[Value]) -> Vec<String> {
    let pattern = injected_path_pattern();
    let mut paths: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for message in messages {
        if message.get("role").and_then(Value::as_str) != Some("user") {
            continue;
        }
        let Some(content) = message.get("content").and_then(Value::as_str) else {
            continue;
        };
        for captures in pattern.captures_iter(content) {
            let raw = captures.get(1).map(|value| value.as_str()).unwrap_or("");
            // 块里的 path 是 JSON.stringify 出来的，反斜杠要反转义后才是真实路径
            let unescaped = unescape_json_string(raw);
            let normalized = normalize_path(&unescaped);
            if seen.insert(normalized.clone()) {
                paths.push(normalized);
            }
        }
    }
    paths
}

fn unescape_json_string(value: &str) -> String {
    serde_json::from_str::<String>(&format!("\"{value}\"")).unwrap_or_else(|_| value.to_owned())
}

/// `value.replace(/\/g, "/").replace(/^\.\//, "")`：统一正斜杠并剥掉一个前导 `./`。
fn normalize_path(value: &str) -> String {
    let slashed = value.replace('\\', "/");
    match slashed.strip_prefix("./") {
        Some(rest) => rest.to_owned(),
        None => slashed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mentions_need_a_word_boundary_and_dedupe() {
        assert_eq!(
            extract_file_mentions("see @a.ts and @a.ts plus @\"b c.ts\""),
            vec!["a.ts".to_owned(), "b c.ts".to_owned()]
        );
        // 邮箱不算（@ 前面是字母）
        assert!(extract_file_mentions("mail me@example.com").is_empty());
        // 句尾标点被剥掉
        assert_eq!(
            extract_file_mentions("look at @src/main.rs,"),
            vec!["src/main.rs".to_owned()]
        );
    }

    #[test]
    fn attachment_paths_only_come_from_the_head_block() {
        let text = "【附件】a.ts · D:/w/a.ts\n【附件】b.pdf · D:/w/b.pdf\n\n正文里 【附件】c · D:/w/c 不算";
        assert_eq!(
            extract_attachment_paths(text),
            vec!["D:/w/a.ts".to_owned(), "D:/w/b.pdf".to_owned()]
        );
    }

    #[test]
    fn skill_reference_is_detected_only_in_the_head_block() {
        assert!(has_skill_reference(
            "【技能引用】前端规范 · skill-1\n\n请按这个规范改"
        ));
        assert!(has_skill_reference(
            "【附件】a.ts · D:/w/a.ts\n【技能引用】x · skill\n\n正文"
        ));
        assert!(!has_skill_reference("普通消息里提到【技能引用】不算"));
        assert!(!has_skill_reference("正文\n\n【技能引用】x · skill"));
    }

    #[test]
    fn reference_header_stripping_and_labels() {
        let text = "【附件】a.ts · D:/w/a.ts\n【技能引用】x · skill\n\n正文";
        assert_eq!(strip_reference_header(text), "正文");
        assert_eq!(reference_label(text), "附件：a.ts · 技能：x");
        // 正文里出现引用行不算首部块
        assert_eq!(
            strip_reference_header("正文 【附件】a · D:/a"),
            "正文 【附件】a · D:/a"
        );
        assert_eq!(reference_label("正文 【附件】a · D:/a"), "");
    }

    #[test]
    fn token_budget_follows_the_context_window() {
        assert_eq!(mention_token_budget(None), 8_000.0);
        assert_eq!(mention_token_budget(Some(0.0)), 8_000.0);
        assert_eq!(mention_token_budget(Some(-5.0)), 8_000.0);
        assert_eq!(mention_token_budget(Some(f64::NAN)), 8_000.0);
        assert_eq!(mention_token_budget(Some(10_000.0)), 2_000.0);
        assert_eq!(mention_token_budget(Some(200_000.0)), 10_000.0);
        assert_eq!(mention_token_budget(Some(1_000_000.0)), 12_000.0);
    }

    #[test]
    fn win32_resolution_normalizes_separators_and_dot_segments() {
        assert_eq!(resolve_absolute("D:/a/../b/", Platform::Win32), "D:\\b");
        assert_eq!(resolve_absolute("D:\\a\\.\\b", Platform::Win32), "D:\\a\\b");
        assert_eq!(resolve_absolute("/a/../b/", Platform::Posix), "/b");
    }

    #[test]
    fn injected_paths_are_unescaped_and_normalized() {
        let messages = vec![serde_json::json!({
            "role": "user",
            "content": "{\"path\":\"D:\\\\w\\\\a.ts\"} {\"path\":\"D:/w/a.ts\"}",
        })];
        assert_eq!(
            collect_injected_paths(&messages),
            vec!["D:/w/a.ts".to_owned()]
        );
    }
}
