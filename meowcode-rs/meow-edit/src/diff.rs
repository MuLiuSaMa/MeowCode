//! diff 渲染与统计（对齐 `src/agent/diff.ts` 的纯逻辑部分）。
//!
//! 审批预览与「审阅」会话记录共用同一份渲染；`countDiffStats` 则是回合末「已编辑 N 个文件」
//! 与审阅面板的同一口径。文件读写相关的那几个 `preview*Diff` 不在这里（要 edit-content /
//! patch / paths），留给编辑执行器批次。

/// 超长 diff 的截断上限（UTF-16 码元）。
const MAX_DIFF_CHARS: usize = 20_000;
/// DP 表的单元格上限：超过后只给行数摘要，避免大文件卡死 agent server。
const MAX_DIFF_CELLS: usize = 4_000_000;
/// 审批 / 审阅只需要改动附近的上下文。
const DIFF_CONTEXT_LINES: usize = 3;

#[derive(Debug, Clone, PartialEq, Eq)]
struct DiffLine {
    text: String,
    marker: char,
}

fn push_leading_context(result: &mut Vec<DiffLine>, lines: &[String], upto: usize) {
    let hidden = upto.saturating_sub(DIFF_CONTEXT_LINES);
    if hidden > 0 {
        result.push(DiffLine {
            text: format!("... {hidden} unchanged lines ..."),
            marker: ' ',
        });
        for line in &lines[hidden..upto] {
            result.push(DiffLine {
                text: line.clone(),
                marker: ' ',
            });
        }
        return;
    }
    for line in &lines[..upto] {
        result.push(DiffLine {
            text: line.clone(),
            marker: ' ',
        });
    }
}

fn push_trailing_context(result: &mut Vec<DiffLine>, lines: &[String], from: usize) {
    let count = lines.len() - from;
    let visible = count.min(DIFF_CONTEXT_LINES);
    for line in &lines[from..from + visible] {
        result.push(DiffLine {
            text: line.clone(),
            marker: ' ',
        });
    }
    if count > visible {
        result.push(DiffLine {
            text: format!("... {} unchanged lines ...", count - visible),
            marker: ' ',
        });
    }
}

/// `content.split(/\r?\n/)` 再丢掉结尾的空串。
fn split_lines(content: &str) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    let bytes = content.as_bytes();
    let mut start = 0;
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'\n' {
            let end = if index > start && bytes[index - 1] == b'\r' {
                index - 1
            } else {
                index
            };
            lines.push(content[start..end].to_owned());
            index += 1;
            start = index;
        } else {
            index += 1;
        }
    }
    lines.push(content[start..].to_owned());
    if lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }
    lines
}

fn diff_lines(before: &str, after: &str) -> Vec<DiffLine> {
    let left = split_lines(before);
    let right = split_lines(after);

    let mut start = 0;
    while start < left.len() && start < right.len() && left[start] == right[start] {
        start += 1;
    }
    let mut end_left = left.len();
    let mut end_right = right.len();
    while end_left > start && end_right > start && left[end_left - 1] == right[end_right - 1] {
        end_left -= 1;
        end_right -= 1;
    }

    let before_middle = &left[start..end_left];
    let after_middle = &right[start..end_right];

    // 超大改动不构建 O(n·m) 表：审批时给行数摘要即可
    if before_middle.len().saturating_mul(after_middle.len()) > MAX_DIFF_CELLS {
        let mut coarse: Vec<DiffLine> = Vec::new();
        push_leading_context(&mut coarse, &left, start);
        coarse.push(DiffLine {
            text: format!(
                "... [diff omitted: {} lines removed, {} lines added]",
                before_middle.len(),
                after_middle.len()
            ),
            marker: '-',
        });
        push_trailing_context(&mut coarse, &left, end_left);
        return coarse;
    }

    let rows = before_middle.len() + 1;
    let columns = after_middle.len() + 1;
    let mut table = vec![0usize; rows * columns];
    let cell = |row: usize, column: usize| row * columns + column;
    for row in (0..rows.saturating_sub(1)).rev() {
        for column in (0..columns.saturating_sub(1)).rev() {
            table[cell(row, column)] = if before_middle[row] == after_middle[column] {
                table[cell(row + 1, column + 1)] + 1
            } else {
                table[cell(row + 1, column)].max(table[cell(row, column + 1)])
            };
        }
    }

    let mut result: Vec<DiffLine> = Vec::new();
    push_leading_context(&mut result, &left, start);

    let mut row = 0;
    let mut column = 0;
    while row < before_middle.len() && column < after_middle.len() {
        if before_middle[row] == after_middle[column] {
            result.push(DiffLine {
                text: before_middle[row].clone(),
                marker: ' ',
            });
            row += 1;
            column += 1;
            continue;
        }
        if table[cell(row + 1, column)] >= table[cell(row, column + 1)] {
            result.push(DiffLine {
                text: before_middle[row].clone(),
                marker: '-',
            });
            row += 1;
        } else {
            result.push(DiffLine {
                text: after_middle[column].clone(),
                marker: '+',
            });
            column += 1;
        }
    }
    while row < before_middle.len() {
        result.push(DiffLine {
            text: before_middle[row].clone(),
            marker: '-',
        });
        row += 1;
    }
    while column < after_middle.len() {
        result.push(DiffLine {
            text: after_middle[column].clone(),
            marker: '+',
        });
        column += 1;
    }
    push_trailing_context(&mut result, &left, end_left);
    result
}

/// `countDiffStats`：只数 `+ ` / `- ` 正文行，跳过 `---` / `+++` 文件头、`@@` 段头与截断提示。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiffStats {
    pub added: usize,
    pub removed: usize,
}

pub fn count_diff_stats(diff: &str) -> DiffStats {
    let mut added = 0;
    let mut removed = 0;
    for line in diff.split('\n') {
        if line.starts_with("+ ") {
            added += 1;
        } else if line.starts_with("- ") {
            removed += 1;
        }
    }
    DiffStats { added, removed }
}

fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// `output.slice(0, MAX_DIFF_CHARS)`（UTF-16 码元）。切在代理对中间时输出 U+FFFD，
/// Node 会留落单代理项——与仓库其它 UTF-16 切片的偏差同款。
fn slice_head_utf16(text: &str, keep: usize) -> String {
    let taken: Vec<u16> = text.encode_utf16().take(keep).collect();
    String::from_utf16_lossy(&taken)
}

/// `renderDiff`：统一 diff 文本；`before === after` 回 `None`。
pub fn render_diff(target: &str, before: &str, after: &str) -> Option<String> {
    if before == after {
        return None;
    }
    let lines = diff_lines(before, after);
    let mut parts: Vec<String> = Vec::new();
    parts.push(if before.is_empty() {
        "--- /dev/null".to_owned()
    } else {
        format!("--- a/{target}")
    });
    parts.push(format!("+++ b/{target}"));
    parts.push("@@".to_owned());
    for line in &lines {
        parts.push(format!("{} {}", line.marker, line.text));
    }
    if !after.ends_with('\n') {
        parts.push("\\ No newline at end of file".to_owned());
    }
    let output = parts.join("\n");
    if utf16_len(&output) <= MAX_DIFF_CHARS {
        return Some(output);
    }
    Some(format!(
        "{}\n... [diff truncated]",
        slice_head_utf16(&output, MAX_DIFF_CHARS)
    ))
}

/// `renderChangeSnippet`：编辑回执用的紧凑片段，只给改动附近的行。
pub fn render_change_snippet(
    target: &str,
    before: &str,
    after: &str,
    max_lines: usize,
) -> Option<String> {
    if before == after {
        return None;
    }
    let lines = diff_lines(before, after);
    let shown = &lines[..lines.len().min(max_lines)];
    let body = shown
        .iter()
        .map(|line| format!("{} {}", line.marker, line.text))
        .collect::<Vec<_>>()
        .join("\n");
    let hidden = lines.len() - shown.len();
    let mut parts: Vec<String> = vec![format!("--- a/{target}"), format!("+++ b/{target}")];
    if !body.is_empty() {
        parts.push(body);
    }
    if hidden > 0 {
        parts.push(format!("... [{hidden} more diff lines]"));
    }
    Some(parts.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identical_content_has_no_diff() {
        assert_eq!(render_diff("a.ts", "x\n", "x\n"), None);
        assert_eq!(render_change_snippet("a.ts", "x\n", "x\n", 24), None);
    }

    #[test]
    fn small_change_keeps_three_lines_of_context() {
        let before = "1\n2\n3\n4\n5\n6\n7\n8\n9\n";
        let after = "1\n2\n3\n4\nX\n6\n7\n8\n9\n";
        let diff = render_diff("a.ts", before, after).unwrap();
        assert!(diff.starts_with("--- a/a.ts\n+++ b/a.ts\n@@"));
        assert!(diff.contains("- 5"));
        assert!(diff.contains("+ X"));
        assert!(diff.contains("... 1 unchanged lines ..."));
        // 末尾有换行 → 不追加 "No newline"
        assert!(!diff.contains("No newline at end of file"));
    }

    #[test]
    fn new_file_uses_dev_null_header() {
        let diff = render_diff("a.ts", "", "hello\n").unwrap();
        assert!(diff.starts_with("--- /dev/null\n+++ b/a.ts\n@@"));
        assert!(diff.contains("+ hello"));
    }

    #[test]
    fn missing_trailing_newline_is_annotated() {
        let diff = render_diff("a.ts", "a\n", "b").unwrap();
        assert!(diff.ends_with("\\ No newline at end of file"));
    }

    #[test]
    fn stats_only_count_body_lines() {
        let diff = "--- a/x\n+++ b/x\n@@\n- old\n+ new\n... [diff truncated]\n";
        assert_eq!(
            count_diff_stats(diff),
            DiffStats {
                added: 1,
                removed: 1
            }
        );
    }

    #[test]
    fn snippet_reports_hidden_lines() {
        let before = (1..=30)
            .map(|n| n.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        let after = before.replace("15", "X");
        let snippet = render_change_snippet("a.ts", &before, &after, 2).unwrap();
        assert!(snippet.ends_with("more diff lines]"));
    }

    #[test]
    fn oversized_diff_is_truncated() {
        // 1900 × 1900 = 361 万 ≤ MAX_DIFF_CELLS（走完整 DP），但输出远超 2 万字符
        let before = (0..1_900)
            .map(|n| format!("a{n}"))
            .collect::<Vec<_>>()
            .join("\n");
        let after = (0..1_900)
            .map(|n| format!("b{n}"))
            .collect::<Vec<_>>()
            .join("\n");
        let diff = render_diff("a.ts", &before, &after).unwrap();
        assert!(diff.ends_with("... [diff truncated]"));
        assert!(utf16_len(&diff) < 20_100);
    }

    #[test]
    fn huge_middle_falls_back_to_a_line_summary() {
        let before = (0..3_000)
            .map(|n| format!("l{n}"))
            .collect::<Vec<_>>()
            .join("\n");
        let after = (0..3_000)
            .map(|n| format!("r{n}"))
            .collect::<Vec<_>>()
            .join("\n");
        // 3000 × 3000 = 900 万 > MAX_DIFF_CELLS
        let diff = render_diff("a.ts", &before, &after).unwrap();
        assert!(diff.contains("... [diff omitted: 3000 lines removed, 3000 lines added]"));
    }
}
