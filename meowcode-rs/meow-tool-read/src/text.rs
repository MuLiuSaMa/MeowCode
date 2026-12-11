//! 文本读取失败的模型可读提示（对齐 `src/agent/tools.ts` 的 `textFileProblem`）。
//!
//! read / write / edit 共用同一套判定；文案逐字照抄——模型会照着这句话去改用别的手段。

use meow_patch::text::{MAX_TEXT_BYTES, TextFailure};

use crate::jsutil::number_to_string;
use crate::result::ToolResult;

/// `textFileProblem(name, failure)`。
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
            "{name} is {} bytes, above the {MAX_TEXT_BYTES}-byte limit these tools will rewrite in full. Read the part you need with read_file offset/limit.",
            number_to_string(size as f64)
        ),
        TextFailure::Missing => format!("{name} not found."),
    };
    ToolResult::output_ok(output, false)
}

/// `content.split(/\r?\n/)`。
pub fn split_lines(content: &str) -> Vec<&str> {
    let bytes = content.as_bytes();
    let mut lines = Vec::new();
    let mut start = 0;
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'\n' {
            let end = if index > start && bytes[index - 1] == b'\r' {
                index - 1
            } else {
                index
            };
            lines.push(&content[start..end]);
            index += 1;
            start = index;
        } else {
            index += 1;
        }
    }
    lines.push(&content[start..]);
    lines
}

/// `text.replace(/\r?\n$/, "")`：只剥掉结尾的一处换行。
pub fn strip_trailing_newline(text: &str) -> &str {
    if let Some(stripped) = text.strip_suffix('\n') {
        stripped.strip_suffix('\r').unwrap_or(stripped)
    } else {
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failure_messages_match_node() {
        assert_eq!(
            text_file_problem("a.txt", TextFailure::Missing, 0).output(),
            "a.txt not found."
        );
        assert_eq!(
            text_file_problem("a.txt", TextFailure::Directory, 0).output(),
            "a.txt is a directory, not a file."
        );
        assert!(
            text_file_problem("a.bin", TextFailure::Binary, 10)
                .output()
                .starts_with("a.bin looks like a binary file (NUL byte in the first 4096 bytes)")
        );
        assert!(
            text_file_problem("a.txt", TextFailure::TooLarge, 5)
                .output()
                .contains("is 5 bytes, above the 4194304-byte limit")
        );
    }

    #[test]
    fn line_splitting_matches_the_regex() {
        assert_eq!(split_lines("a\r\nb\n"), vec!["a", "b", ""]);
        assert_eq!(split_lines(""), vec![""]);
        assert_eq!(split_lines("a\rb"), vec!["a\rb"]);
    }

    #[test]
    fn only_one_trailing_newline_is_stripped() {
        assert_eq!(strip_trailing_newline("a\n"), "a");
        assert_eq!(strip_trailing_newline("a\r\n"), "a");
        assert_eq!(strip_trailing_newline("a\n\n"), "a\n");
        assert_eq!(strip_trailing_newline("a\r"), "a\r");
    }
}
