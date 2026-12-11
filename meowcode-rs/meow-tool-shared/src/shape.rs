//! 工具输出的整形（对齐 `src/agent/tools.ts` 的 `truncateOutput` / `truncateMiddle` /
//! `toolResult` / `truncateWithSpill` / `degradeStructuredOutput`）。
//!
//! 预算一律按 **token** 而不是字符：中文 1 字 ≈ 1 token，按字符会让中文仓库的单次输出
//! 膨胀约 4 倍。裁剪与估算都委托给 `meow-context`（与 Node 逐字节对齐的两块），
//! 这里只负责「用哪套预算、提示文案写什么、什么时候落盘」。

use std::path::Path;

use meow_context::js;
use meow_context::tool_budget::truncate_to_tokens;
use meow_context::{estimate_tokens, estimate_tool_definitions_tokens};
use serde_json::Value;

use crate::tool_result::ToolResult;

/// 工具输出按 token 预算，而不是字符（中文 1 字 ≈ 1 token）。
pub const MAX_OUTPUT_TOKENS: f64 = 3_000.0;
/// 结构化搜索结果（grep/glob）超过这个预算就先落盘再降级，模型按需续读。
pub const STRUCTURED_OUTPUT_TOKENS: f64 = 2_000.0;
/// 命令输出保留头 + 尾的预算。
pub const MAX_COMMAND_TOKENS: f64 = 3_000.0;

/// `truncateOutput` 的返回值。
#[derive(Debug, Clone, PartialEq)]
pub struct Truncated {
    pub output: String,
    pub truncated: bool,
}

/// `truncateMiddle` 的返回值。
#[derive(Debug, Clone, PartialEq)]
pub struct MiddleTruncated {
    pub output: String,
    pub truncated: bool,
    /// 被省略的 token 估算（整数，`Math.round` 之后）。
    pub omitted: f64,
    /// 原文按 `/\r?\n/` 切出来的行数。
    pub lines: usize,
}

/// `truncateWithSpill` / `degradeStructuredOutput` 的返回值。
#[derive(Debug, Clone, PartialEq)]
pub struct SpillResult {
    pub output: String,
    pub truncated: bool,
    /// 完整内容已落盘的相对路径；落盘失败时为 `None`。
    pub spilled: Option<String>,
}

/// `truncateOutput(text, maxTokens = MAX_OUTPUT_TOKENS)`。
pub fn truncate_output(text: &str, max_tokens: Option<f64>) -> Truncated {
    let truncated = truncate_to_tokens(text, max_tokens.unwrap_or(MAX_OUTPUT_TOKENS), None, None);
    Truncated {
        output: truncated.text,
        truncated: truncated.truncated,
    }
}

/// `text.split(/\r?\n/).length`：只有 `\n`（含 `\r\n`）算换行，落单的 `\r` 不算。
fn line_count(text: &str) -> usize {
    text.bytes().filter(|byte| *byte == b'\n').count() + 1
}

/// 命令输出保留头 + 尾：开头常有运行环境 / 首个错误，结尾常有汇总诊断。
/// 中段省略，完整内容由调用方落盘。
pub fn truncate_middle(text: &str, max_tokens: Option<f64>) -> MiddleTruncated {
    let lines = line_count(text);
    let note = |omitted: f64, total: f64| {
        format!(
            "... [truncated {} of {} tokens in the middle; {} lines total]",
            js::number_to_string(omitted),
            js::number_to_string(total),
            lines
        )
    };
    let truncated = truncate_to_tokens(
        text,
        max_tokens.unwrap_or(MAX_COMMAND_TOKENS),
        Some(1.0 / 3.0),
        Some(&note),
    );
    MiddleTruncated {
        output: truncated.text,
        truncated: truncated.truncated,
        omitted: truncated.omitted_tokens,
        lines,
    }
}

/// `toolResult(output, ok = true)`：所有内置工具的收口。
pub fn tool_result(output: &str, ok: bool) -> ToolResult {
    let truncated = truncate_output(output, None);
    ToolResult::from_pairs(&[
        ("output", Value::String(truncated.output)),
        ("ok", Value::Bool(ok)),
    ])
}

/// 通用截断收口：超预算就把完整文本落盘，并在头尾之间留一条可续读指针。
///
/// 与 [`degrade_structured_output`] 是同一套约定（落盘 + `read_file (offset/limit)`），
/// 区别只在于不要求结果是结构化搜索结果。动态工具（MCP / 插件）与 `task` 子 Agent
/// 的报告都走这里 —— 它们的输出一旦被裸截断，模型就再也拿不回全文了。
pub fn truncate_with_spill(
    workspace: &Path,
    tool: &str,
    text: &str,
    max_tokens: Option<f64>,
) -> SpillResult {
    let budget = max_tokens.unwrap_or(MAX_OUTPUT_TOKENS);
    if estimate_tokens(text, None) <= budget {
        return SpillResult {
            output: text.to_owned(),
            truncated: false,
            spilled: None,
        };
    }
    // Node 的 `.catch(() => null)`：落盘失败不阻断结果，只换一条没有路径的提示。
    let saved = meow_tool_core::persist_tool_output(workspace, tool, text).ok();
    let note = |omitted: f64, original: f64| match &saved {
        Some(saved) => format!(
            "... [{} of {} tokens omitted; full output saved to {saved} — read that path with read_file (offset/limit)]",
            js::number_to_string(omitted),
            js::number_to_string(original)
        ),
        None => format!(
            "... [{} of {} tokens omitted; narrow the result or re-run with a smaller scope]",
            js::number_to_string(omitted),
            js::number_to_string(original)
        ),
    };
    let truncated = truncate_to_tokens(text, budget, None, Some(&note));
    SpillResult {
        output: truncated.text,
        truncated: truncated.truncated,
        spilled: saved,
    }
}

/// 结构化搜索结果降级：超过 token 预算时头尾保留，完整结果落盘并给分页提示。
///
/// 模型拿到落盘路径后可以用 `read_file` + offset 续读，不必重跑同一次搜索 ——
/// 重跑一次的成本（整个上下文重发）远高于读落盘文件。
/// 只用于 grep / glob：`run_command` 的输出是诊断信息，绝不能这样降级。
pub fn degrade_structured_output(
    workspace: &Path,
    tool: &str,
    output: &str,
    spill_text: Option<&str>,
) -> SpillResult {
    let already_capped = spill_text.is_some_and(|text| text != output);
    if estimate_tokens(output, None) <= STRUCTURED_OUTPUT_TOKENS && !already_capped {
        return SpillResult {
            output: output.to_owned(),
            truncated: false,
            spilled: None,
        };
    }
    // 尾部 "... [truncated ...]" / "... [no matches]" 之类的提示行要保留，否则模型不知道结果被截过
    let (body, notice) = split_trailing_notice(output);
    // 落盘写完整结果：搜索层的内联裁剪不该影响 artifact 的完整性
    let full = spill_text.unwrap_or(output);
    let saved = meow_tool_core::persist_tool_output(workspace, tool, full).ok();
    let over = estimate_tokens(body, None) > STRUCTURED_OUTPUT_TOKENS;
    let bounded = if over {
        let note = |omitted: f64, total: f64| match &saved {
            Some(saved) => format!(
                "... [{} of {} tokens omitted; full result saved to {saved} — page it with read_file (offset/limit) instead of re-running this search]",
                js::number_to_string(omitted),
                js::number_to_string(total)
            ),
            None => format!(
                "... [{} of {} tokens omitted; narrow the pattern to see more]",
                js::number_to_string(omitted),
                js::number_to_string(total)
            ),
        };
        truncate_to_tokens(body, STRUCTURED_OUTPUT_TOKENS, None, Some(&note)).text
    } else {
        body.to_owned()
    };
    // 搜索层已经裁过、但正文仍在预算内：保留截断回执，不能因为「够短」丢掉落盘路径
    let spill_hint = match (&saved, over, already_capped) {
        (Some(saved), false, true) => format!(
            "\n... [full result saved to {saved} — page it with read_file (offset/limit) instead of re-running this search]"
        ),
        _ => String::new(),
    };
    SpillResult {
        output: format!("{bounded}{spill_hint}{notice}"),
        truncated: true,
        spilled: saved,
    }
}

/// `/(\n\.\.\. \[[^\n]*\])+$/` 的手写等价物。
///
/// 两个细节必须与正则一致，否则落盘提示会被塞进正文中间：
/// 1. **起点取最左**：正则从左往右试，能一路吃到串尾的最早那个 `\n` 就是匹配起点，
///    所以正文 = 起点之前的所有内容（中间夹着非提示行的块整体不算）；
/// 2. **捕获组只留最后一次迭代**：`+` 量词下的分组只保留最后一个匹配，
///    也就是「只保留最后一条提示行」，前面几条会被丢掉。
fn split_trailing_notice(output: &str) -> (&str, &str) {
    // 每行（不含 `\n`）的起始字节偏移；第 0 行从 0 开始。
    let mut starts: Vec<usize> = vec![0];
    for (index, byte) in output.bytes().enumerate() {
        if byte == b'\n' {
            starts.push(index + 1);
        }
    }
    let count = starts.len();
    let line = |index: usize| {
        let start = starts[index];
        let end = if index + 1 < count {
            starts[index + 1] - 1
        } else {
            output.len()
        };
        &output[start..end]
    };
    // `\n` + `... [` + `[^\n]*` + `]`：整行必须以 `... [` 开头、以 `]` 结尾。
    let is_notice = |index: usize| {
        let text = line(index);
        text.len() >= 6 && text.starts_with("... [") && text.ends_with(']')
    };
    // 从 1 开始：匹配块必须以 `\n` 开头，所以第 0 行永远不在块里。
    let Some(first) = (1..count).find(|index| (*index..count).all(is_notice)) else {
        return (output, "");
    };
    (
        &output[..starts[first] - 1],
        &output[starts[count - 1] - 1..],
    )
}

/// 单个工具定义在注册表里占多少 token（`estimateToolDefinitionsTokens([definition])`）。
pub(crate) fn definition_tokens(definition: &Value) -> f64 {
    estimate_tool_definitions_tokens(&Value::Array(vec![definition.clone()]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trailing_notice_keeps_only_the_last_line() {
        let (body, notice) = split_trailing_notice("rows\n... [a]\n... [b]\n... [c]");
        assert_eq!(body, "rows");
        assert_eq!(notice, "\n... [c]");
    }

    #[test]
    fn trailing_notice_starts_after_the_last_non_notice_line() {
        let (body, notice) = split_trailing_notice("rows\n... [a]\nnot a notice\n... [c]");
        assert_eq!(body, "rows\n... [a]\nnot a notice");
        assert_eq!(notice, "\n... [c]");
    }

    #[test]
    fn no_trailing_notice_keeps_everything() {
        assert_eq!(
            split_trailing_notice("... [leading]"),
            ("... [leading]", "")
        );
        assert_eq!(
            split_trailing_notice("body\n... [open"),
            ("body\n... [open", "")
        );
        assert_eq!(split_trailing_notice(""), ("", ""));
        // CRLF：`\r` 属于上一行，提示行本身仍然整行匹配
        assert_eq!(
            split_trailing_notice("body\r\n... [crlf]"),
            ("body\r", "\n... [crlf]")
        );
        // 串尾是空行：最后一行 "" 不匹配，整块不成立
        assert_eq!(
            split_trailing_notice("body\n... [x]\r\n... [y]\r\n"),
            ("body\n... [x]\r\n... [y]\r\n", "")
        );
    }

    #[test]
    fn line_count_ignores_lone_carriage_returns() {
        assert_eq!(line_count(""), 1);
        assert_eq!(line_count("a\nb"), 2);
        assert_eq!(line_count("a\r\nb"), 2);
        assert_eq!(line_count("a\rb"), 1);
        assert_eq!(line_count("a\n"), 2);
    }

    #[test]
    fn truncate_middle_reports_lines_and_omitted_tokens() {
        let result = truncate_middle(&"x".repeat(400), Some(10.0));
        assert!(result.truncated);
        assert_eq!(result.lines, 1);
        assert!(result.omitted >= 1.0);
        assert!(result.output.contains("in the middle; 1 lines total]"));
    }
}
