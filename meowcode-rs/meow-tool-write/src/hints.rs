//! 回给模型的辅助文案：整文件重写护栏、not-found / not-unique 线索、编辑回执。
//!
//! 这几段都是**逐字契约**——模型会照着 `Closest lines in the file:` 去改下一轮请求，
//! 少一行、少一个百分号，行为就变了。所有切片（`slice(0, 200)` / `slice(0, 4000)` /
//! `slice(0, 60)`）都按 UTF-16 码元，理由见 [`crate::js`]。

use std::collections::HashMap;

use meow_edit::render_change_snippet;
use meow_patch::{EditLevel, TextFailure, level_label, line_of_offset};
use meow_store::js::{is_js_space, to_lower_js, trim_js};

use crate::ToolResult;
use crate::js::{slice_head_utf16, split_crlf_lines};

/// 编辑回执里最多内联多少行 diff（`renderChangeSnippet` 的默认 `maxLines`）。
const RECEIPT_SNIPPET_LINES: usize = 24;

/// 整文件重写护栏的触发线：旧文件至少这么多行才判。
const REWRITE_GUARD_MIN_LINES: usize = 40;
/// 改动比例低于它就拒绝（`ratio >= 0.35` 放行）。
const REWRITE_GUARD_RATIO: f64 = 0.35;

/// 文本安全读取失败时的模型可读提示；read / write / edit 共用同一套判定。
pub fn text_file_problem(name: &str, failure: TextFailure, size: u64) -> ToolResult {
    let output = match failure {
        TextFailure::Directory => format!("{name} is a directory, not a file."),
        TextFailure::Binary => format!(
            "{name} looks like a binary file (NUL byte in the first 4096 bytes); these tools only handle UTF-8 text."
        ),
        TextFailure::NotUtf8 => format!(
            "{name} is not valid UTF-8 (possibly GBK/ANSI). Reading it would produce mojibake and writing it back would destroy the original bytes. Convert the file to UTF-8 first."
        ),
        TextFailure::TooLarge => format!(
            "{name} is {size} bytes, above the {}-byte limit these tools will rewrite in full. Read the part you need with read_file offset/limit.",
            meow_patch::MAX_TEXT_BYTES
        ),
        TextFailure::Missing => format!("{name} not found."),
    };
    ToolResult { output, ok: false }
}

/// 整文件重写护栏：新内容保留了大部分旧行时，`edit_file` 便宜一个数量级。
/// 只在文件足够大时生效，避免拦掉小文件或生成文件的正常覆盖。
pub fn rewrite_guard(_name: &str, before: &str, content: &str) -> Option<String> {
    let mut before_lines = split_crlf_lines(before);
    if before_lines.last() == Some(&"") {
        before_lines.pop();
    }
    if before_lines.len() < REWRITE_GUARD_MIN_LINES {
        return None;
    }
    // Node 只把 `\r\n` 归一成 `\n`，落单的 `\r` 留在行内——照做，否则两边的行池会错位
    let normalized = content.replace("\r\n", "\n");
    let mut after_lines: Vec<&str> = normalized.split('\n').collect();
    if after_lines.last() == Some(&"") {
        after_lines.pop();
    }

    let mut pool: HashMap<String, usize> = HashMap::new();
    for line in &before_lines {
        *pool.entry((*line).to_owned()).or_insert(0) += 1;
    }
    let mut kept = 0usize;
    for line in &after_lines {
        let count = pool.get(*line).copied().unwrap_or(0);
        if count > 0 {
            kept += 1;
            pool.insert((*line).to_owned(), count - 1);
        }
    }

    let changed = after_lines.len() as f64 - kept as f64;
    let denominator = before_lines.len().max(after_lines.len()).max(1) as f64;
    let ratio = changed / denominator;
    if ratio >= REWRITE_GUARD_RATIO {
        return None;
    }
    Some(format!(
        "write_file refused: this rewrite only changes {}% of {} lines. \
Use edit_file or multi_edit instead — they cost a fraction of the tokens. \
If a full rewrite is really intended, call write_file again with force: true.",
        (ratio * 100.0).round(),
        before_lines.len()
    ))
}

/// `/^\s*\d+:\s/m`：oldString 里有没有 read_file 的显示行号前缀。
///
/// `m` 标志让 `^` 落在每个行终止符之后，而 `\s*` 又能跨行——所以实现上就是
/// 「从任意行首出发，跳过空白、要求至少一位数字、一个冒号、再跟一个空白」。
fn has_line_number_prefix(text: &str) -> bool {
    fn is_line_terminator(ch: char) -> bool {
        matches!(ch, '\n' | '\r' | '\u{2028}' | '\u{2029}')
    }
    let chars: Vec<char> = text.chars().collect();
    for start in 0..=chars.len() {
        if start > 0 && !is_line_terminator(chars[start - 1]) {
            continue;
        }
        let mut index = start;
        while index < chars.len() && is_js_space(chars[index]) {
            index += 1;
        }
        let digits_start = index;
        while index < chars.len() && chars[index].is_ascii_digit() {
            index += 1;
        }
        if index == digits_start {
            continue;
        }
        if index >= chars.len() || chars[index] != ':' {
            continue;
        }
        index += 1;
        if index < chars.len() && is_js_space(chars[index]) {
            return true;
        }
    }
    false
}

/// `line.replace(/^\s*\d+:\s?/, "")`（无 `m` 标志，锚定串首）。
fn strip_leading_line_number(line: &str) -> &str {
    let trimmed = line.trim_start_matches(is_js_space);
    let digits = trimmed.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 {
        return line;
    }
    let Some(after_colon) = trimmed[digits..].strip_prefix(':') else {
        return line;
    };
    match after_colon.chars().next() {
        Some(ch) if is_js_space(ch) => &after_colon[ch.len_utf8()..],
        _ => after_colon,
    }
}

/// not-found 时给模型可行动的线索：最近似的行 + 行号，小文件直接附全文。
/// 这比"再读一次文件"便宜得多（一次 400 行读 ≈ 4k token + 一个往返）。
pub fn not_found_hint(content: &str, old_string: &str) -> String {
    let lines = split_crlf_lines(content);
    let mut notes: Vec<String> = Vec::new();
    if has_line_number_prefix(old_string) {
        notes.push(
            "Hint: oldString contains \"123: \" style line numbers. read_file adds those for display only — retry without them."
                .to_owned(),
        );
    }
    let first_line = split_crlf_lines(old_string)
        .into_iter()
        .find(|line| !trim_js(line).is_empty());
    let needle = trim_js(strip_leading_line_number(first_line.unwrap_or(""))).to_owned();
    if needle.is_empty() {
        return if notes.is_empty() {
            String::new()
        } else {
            format!("\n{}", notes.join("\n"))
        };
    }

    let lower = to_lower_js(&needle);
    let mut candidates: Vec<String> = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        if candidates.len() >= 3 {
            break;
        }
        if to_lower_js(line).contains(&lower) {
            candidates.push(format!("  L{}: {}", index + 1, slice_head_utf16(line, 200)));
        }
    }
    if !candidates.is_empty() {
        notes.push(format!(
            "Closest lines in the file:\n{}",
            candidates.join("\n")
        ));
    } else if lines.len() <= 80 {
        let body = lines
            .iter()
            .enumerate()
            .map(|(index, line)| format!("{}: {}", index + 1, line))
            .collect::<Vec<_>>()
            .join("\n");
        notes.push(format!(
            "The file has {} lines. Current content:\n{}",
            lines.len(),
            slice_head_utf16(&body, 4000)
        ));
    } else {
        notes.push(format!(
            "The file has {} lines and no line contains \"{}\". Re-read the region you meant to change.",
            lines.len(),
            slice_head_utf16(&needle, 60)
        ));
    }
    format!("\n{}", notes.join("\n"))
}

/// not-unique 时列出全部命中行号，并给出两条出路（补上下文 / replaceAll）。
pub fn not_unique_hint(content: &str, positions: &[usize]) -> String {
    let shown: Vec<String> = positions
        .iter()
        .take(8)
        .map(|offset| format!("L{}", line_of_offset(content, *offset as f64)))
        .collect();
    let more = if positions.len() > shown.len() {
        format!(" (+{} more)", positions.len() - shown.len())
    } else {
        String::new()
    };
    format!(
        "\nFound {} matches at {}{}. Add surrounding lines to make it unique, or pass replaceAll: true to change every occurrence.",
        positions.len(),
        shown.join(", "),
        more
    )
}

/// 编辑回执：改动片段 + "不用再读"，直接掐掉模型复核读的那一次往返。
pub fn edit_receipt(
    name: &str,
    before: &str,
    after: &str,
    count: usize,
    level: EditLevel,
) -> String {
    let mut lines: Vec<String> = vec![if count > 1 {
        format!("Edited {name} ({count} replacements)")
    } else {
        format!("Edited {name}")
    }];
    if level != EditLevel::Exact {
        lines.push(format!("Note: {}.", level_label(level)));
    }
    if let Some(snippet) = render_change_snippet(name, before, after, RECEIPT_SNIPPET_LINES) {
        lines.push(snippet);
    }
    lines.push("File is up to date; no need to re-read.".to_owned());
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_rewrite_guard_only_fires_on_large_mostly_unchanged_files() {
        let before = (0..50)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let after = before.replace("line 10", "line ten");
        assert!(rewrite_guard("a.txt", &before, &after).is_some());
        // 小文件不拦
        let small = "a\nb\nc\n";
        assert!(rewrite_guard("a.txt", small, "a\nB\nc\n").is_none());
        // 改动够大也不拦
        let rewritten = (0..50)
            .map(|i| format!("other {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rewrite_guard("a.txt", &before, &rewritten).is_none());
    }

    #[test]
    fn the_guard_message_reports_the_rounded_percentage() {
        let before = (0..100)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let after = before.replace("line 0", "line zero");
        let message = rewrite_guard("a.txt", &before, &after).unwrap();
        assert!(
            message.starts_with("write_file refused: this rewrite only changes 1% of 100 lines."),
            "{message}"
        );
    }

    #[test]
    fn not_found_hints_point_at_the_closest_line() {
        let content = "alpha\nbeta\ngamma\n";
        let hint = not_found_hint(content, "Beta");
        assert!(
            hint.starts_with("\nClosest lines in the file:\n  L2: beta"),
            "{hint}"
        );
    }

    #[test]
    fn small_files_without_a_match_dump_their_body() {
        // `split(/\r?\n/)` 会留一个结尾空串，所以 "a\nb\n" 是 3 行——Node 就是这么数的
        let content = "alpha\nbeta\n";
        let hint = not_found_hint(content, "zzz");
        assert_eq!(
            hint,
            "\nThe file has 3 lines. Current content:\n1: alpha\n2: beta\n3: "
        );
    }

    #[test]
    fn line_number_prefixes_are_detected_and_stripped() {
        assert!(has_line_number_prefix("  12: foo"));
        assert!(has_line_number_prefix("a\n3: b"));
        assert!(!has_line_number_prefix("12:foo"));
        assert!(!has_line_number_prefix("foo: bar"));
        assert_eq!(strip_leading_line_number("  12: foo"), "foo");
        assert_eq!(strip_leading_line_number("12:foo"), "foo");
        assert_eq!(strip_leading_line_number("foo"), "foo");

        let hint = not_found_hint("alpha\nbeta\n", "2: zeta");
        assert!(hint.contains("Hint: oldString contains"), "{hint}");
    }

    #[test]
    fn not_unique_hints_list_line_numbers() {
        let content = "x\ny\nx\n";
        let hint = not_unique_hint(content, &[0, 4]);
        assert!(hint.starts_with("\nFound 2 matches at L1, L3."), "{hint}");
    }

    #[test]
    fn receipts_report_replacement_counts_and_fuzzy_levels() {
        let receipt = edit_receipt("a.txt", "a\nb\n", "a\nc\n", 2, EditLevel::Trim);
        assert!(
            receipt.starts_with("Edited a.txt (2 replacements)\nNote: indentation ignored.\n"),
            "{receipt}"
        );
        assert!(
            receipt.ends_with("File is up to date; no need to re-read."),
            "{receipt}"
        );
    }

    #[test]
    fn text_problems_cover_every_failure_reason() {
        assert_eq!(
            text_file_problem("a", TextFailure::Directory, 0).output,
            "a is a directory, not a file."
        );
        assert_eq!(
            text_file_problem("a", TextFailure::Missing, 0).output,
            "a not found."
        );
        assert!(
            text_file_problem("a", TextFailure::TooLarge, 5)
                .output
                .contains("a is 5 bytes, above the 4194304-byte limit")
        );
    }
}
