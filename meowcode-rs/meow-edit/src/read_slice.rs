//! 读文件切片器（对齐 `src/agent/read-slice.ts`）。
//!
//! `read_file` 与 @文件注入共用同一套格式：`N: ` 行号前缀 + `use offset=M` 续读提示。
//! 两条通道格式一旦不同，模型会怀疑 @ 注入不完整而再读一遍——一次往返的代价远高于多注入几百 token。

/// 单行成本：默认按 UTF-16 长度计；@注入传 `estimateTokens` 按 token 计。
pub type CostFn<'a> = &'a dyn Fn(&str) -> f64;

/// `SliceOptions`。`budget` / `start` / `maxLines` 都是 JS 数值（可能是小数或负数）。
#[derive(Clone)]
pub struct SliceOptions<'a> {
    pub budget: f64,
    pub cost: Option<CostFn<'a>>,
    pub start: Option<f64>,
    pub max_lines: Option<f64>,
    pub omit_notes: bool,
}

/// `SliceResult`。
#[derive(Debug, Clone, PartialEq)]
pub struct SliceResult {
    pub text: String,
    pub shown: f64,
    pub total: f64,
    pub last_line: f64,
}

const DEFAULT_MAX_LINES: f64 = 400.0;

/// `content.split(/\r?\n/)`。
fn split_lines(content: &str) -> Vec<&str> {
    let mut lines = Vec::new();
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

fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// `text.slice(0, keep)`（按 UTF-16 码元）。切在代理对中间时 Rust 输出 U+FFFD，
/// Node 会留一个落单代理项——与仓库里其它 UTF-16 切片的偏差同款。
fn slice_head(text: &str, keep: usize) -> String {
    let mut units = text.encode_utf16();
    let taken: Vec<u16> = units.by_ref().take(keep).collect();
    String::from_utf16_lossy(&taken)
}

/// `sliceLinesForModel`。
pub fn slice_lines_for_model(content: &str, options: &SliceOptions<'_>) -> SliceResult {
    let default_cost = |text: &str| utf16_len(text) as f64;
    let cost: &dyn Fn(&str) -> f64 = options.cost.unwrap_or(&default_cost);
    let start = options.start.unwrap_or(1.0).max(1.0);
    let max_lines = options.max_lines.unwrap_or(DEFAULT_MAX_LINES).max(1.0);
    let lines = split_lines(content);
    let mut selected: Vec<String> = Vec::new();
    let mut used = 0.0;
    let mut last_line = start - 1.0;
    let mut clipped_first_line = false;

    let mut index = (start - 1.0) as usize;
    while index < lines.len() && (selected.len() as f64) < max_lines {
        let mut line = format!("{}: {}", index + 1, lines[index]);
        let remaining = options.budget - used;
        if remaining <= 0.0 && !selected.is_empty() {
            break;
        }
        let line_cost = cost(&line);
        if line_cost > remaining && !selected.is_empty() {
            break;
        }
        if line_cost > remaining {
            // 第一行就超预算：按比例硬切，至少给出开头一段，别把整行丢空
            let keep = (((utf16_len(&line) as f64) * remaining) / line_cost).floor() - 40.0;
            let keep = keep.max(0.0) as usize;
            line = format!("{} ... [line truncated]", slice_head(&line, keep));
            clipped_first_line = true;
        }
        used += cost(&line) + 1.0;
        last_line = (index + 1) as f64;
        selected.push(line);
        index += 1;
    }

    let mut notes: Vec<String> = Vec::new();
    if options.omit_notes {
        // 调用方自己拼提示
    } else if last_line < lines.len() as f64 {
        notes.push(format!(
            "... [{} more lines; use offset={}]",
            js_number_to_string(lines.len() as f64 - last_line),
            js_number_to_string(last_line + 1.0)
        ));
    } else if clipped_first_line {
        notes.push(
            "... [the first line alone exceeds the budget; use grep to locate a section]"
                .to_owned(),
        );
    }

    let mut parts: Vec<String> = Vec::new();
    if !selected.is_empty() {
        parts.push(selected.join("\n"));
    }
    parts.extend(notes);
    SliceResult {
        text: parts.join("\n"),
        shown: selected.len() as f64,
        total: lines.len() as f64,
        last_line,
    }
}

/// 模板串里的 `${number}`（只在续读提示里用到：整数与小数两种形态）。
fn js_number_to_string(value: f64) -> String {
    if value.is_nan() {
        return "NaN".to_owned();
    }
    if value.is_infinite() {
        return if value > 0.0 { "Infinity" } else { "-Infinity" }.to_owned();
    }
    if value == 0.0 {
        return "0".to_owned();
    }
    if value.fract() == 0.0 && value.abs() < 1e21 {
        return format!("{value:.0}");
    }
    format!("{value}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options(budget: f64) -> SliceOptions<'static> {
        SliceOptions {
            budget,
            cost: None,
            start: None,
            max_lines: None,
            omit_notes: false,
        }
    }

    #[test]
    fn prefixes_line_numbers_and_appends_the_offset_note() {
        let result = slice_lines_for_model("a\nb\nc", &options(100.0));
        assert_eq!(result.text, "1: a\n2: b\n3: c");
        assert_eq!(result.shown, 3.0);
        assert_eq!(result.total, 3.0);
        assert_eq!(result.last_line, 3.0);
    }

    #[test]
    fn splits_crlf_like_the_regex() {
        let result = slice_lines_for_model("a\r\nb\r\n", &options(100.0));
        // `/\r?\n/` 会把结尾的空串算成一行
        assert_eq!(result.total, 3.0);
        assert_eq!(result.text, "1: a\n2: b\n3: ");
    }

    #[test]
    fn budget_stops_before_the_next_line_and_reports_the_offset() {
        let result = slice_lines_for_model("aaaa\nbbbb\ncccc", &options(8.0));
        assert_eq!(result.shown, 1.0);
        assert_eq!(result.last_line, 1.0);
        assert!(result.text.ends_with("... [2 more lines; use offset=2]"));
    }

    #[test]
    fn start_and_max_lines_are_clamped_like_node() {
        let mut opts = options(1_000.0);
        opts.start = Some(0.0);
        opts.max_lines = Some(0.0);
        let result = slice_lines_for_model("a\nb\nc", &opts);
        assert_eq!(result.shown, 1.0);
        assert_eq!(result.last_line, 1.0);
    }

    #[test]
    fn omit_notes_leaves_the_body_alone() {
        let mut opts = options(8.0);
        opts.omit_notes = true;
        let result = slice_lines_for_model("aaaa\nbbbb", &opts);
        assert_eq!(result.text, "1: aaaa");
    }

    #[test]
    fn a_single_over_budget_line_is_hard_cut() {
        let long = "x".repeat(500);
        let result = slice_lines_for_model(&long, &options(50.0));
        assert!(result.text.contains("... [line truncated]"));
        assert!(result.text.ends_with(
            "... [the first line alone exceeds the budget; use grep to locate a section]"
        ));
    }

    #[test]
    fn custom_cost_drives_the_budget() {
        let cost = |text: &str| (text.encode_utf16().count() as f64 / 4.0).ceil();
        let mut opts = options(4.0);
        opts.cost = Some(&cost);
        let result = slice_lines_for_model("abcdefgh\nijklmnop", &opts);
        assert_eq!(result.shown, 1.0);
    }
}
