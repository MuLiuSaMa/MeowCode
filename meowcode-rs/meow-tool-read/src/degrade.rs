//! 结构化搜索结果降级（对齐 `src/agent/tools.ts` 的 `degradeStructuredOutput`）。
//!
//! 超过 token 预算时头尾保留，完整结果落盘并给分页提示：模型拿到落盘路径后可以用
//! `read_file` + offset 续读，不必重跑同一次搜索——重跑的成本（整个上下文重发）远高于读落盘文件。

use std::path::Path;

use meow_context::estimate_tokens;
use meow_context::tool_budget::truncate_to_tokens;
use meow_tool_core::persist_tool_output;

use crate::jsutil::number_to_string;

/// 结构化搜索结果（grep / glob）超过这个预算就先落盘再降级。
pub const STRUCTURED_OUTPUT_TOKENS: f64 = 2_000.0;

/// `degradeStructuredOutput` 的返回值。
#[derive(Debug, Clone, PartialEq)]
pub struct Degraded {
    pub output: String,
    pub truncated: bool,
    pub spilled: Option<String>,
}

/// `/(\n\.\.\. \[[^\n]*\])+$/` 的手写等价物。
///
/// 不用 `regex` 依赖：这段匹配出现在每一次搜索结果降级上，而 `[[^\n]*]` 的语义
/// （段内不能有换行、`+` 贪婪）与手写反向扫描完全一致；正则引擎反而会在长结果上多花时间。
/// 返回 `(body 结束下标, notice)`。
fn trailing_notice(output: &str) -> Option<(usize, &str)> {
    let bytes = output.as_bytes();
    let mut end = bytes.len();
    let mut start = bytes.len();
    loop {
        if end == 0 || bytes[end - 1] != b']' {
            break;
        }
        // 段内不能含换行，所以段的起点就是 end 之前的最后一个 '\n'
        let Some(newline) = bytes[..end].iter().rposition(|byte| *byte == b'\n') else {
            break;
        };
        if !bytes[newline..end].starts_with(b"\n... [") {
            break;
        }
        start = newline;
        end = newline;
        if end == 0 {
            break;
        }
    }
    if start == bytes.len() {
        None
    } else {
        Some((start, &output[start..]))
    }
}

/// `degradeStructuredOutput(workspace, tool, output, spillText)`。
pub fn degrade_structured_output(
    workspace: &Path,
    tool: &str,
    output: &str,
    spill_text: Option<&str>,
) -> Degraded {
    let already_capped = spill_text.is_some_and(|spill| spill != output);
    if estimate_tokens(output, None) <= STRUCTURED_OUTPUT_TOKENS && !already_capped {
        return Degraded {
            output: output.to_owned(),
            truncated: false,
            spilled: None,
        };
    }
    // 尾部 "... [truncated ...]" 之类的提示行要保留，否则模型不知道结果被截过
    let (body, notice) = match trailing_notice(output) {
        Some((index, notice)) => (&output[..index], notice),
        None => (output, ""),
    };
    // 落盘写完整结果：搜索层的内联裁剪不该影响 artifact 的完整性
    let full = spill_text.unwrap_or(output);
    let saved = persist_tool_output(workspace, tool, full).ok();
    let over = estimate_tokens(body, None) > STRUCTURED_OUTPUT_TOKENS;
    let bounded = if over {
        let note = |omitted: f64, total: f64| match &saved {
            Some(saved) => format!(
                "... [{} of {} tokens omitted; full result saved to {saved} — page it with read_file (offset/limit) instead of re-running this search]",
                number_to_string(omitted),
                number_to_string(total)
            ),
            None => format!(
                "... [{} of {} tokens omitted; narrow the pattern to see more]",
                number_to_string(omitted),
                number_to_string(total)
            ),
        };
        truncate_to_tokens(body, STRUCTURED_OUTPUT_TOKENS, None, Some(&note)).text
    } else {
        body.to_owned()
    };
    // 搜索层已经裁过、但正文仍在预算内：保留截断回执，不能因为「够短」丢掉落盘路径
    let spill_hint = if !over && saved.is_some() && already_capped {
        format!(
            "\n... [full result saved to {} — page it with read_file (offset/limit) instead of re-running this search]",
            saved.as_deref().unwrap_or_default()
        )
    } else {
        String::new()
    };
    Degraded {
        output: format!("{bounded}{spill_hint}{notice}"),
        truncated: true,
        spilled: saved,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_short_result_passes_through_untouched() {
        let workspace = std::env::temp_dir().join("meow-degrade-short");
        let _ = std::fs::remove_dir_all(&workspace);
        std::fs::create_dir_all(&workspace).unwrap();
        let degraded = degrade_structured_output(&workspace, "grep", "a\nb", None);
        assert_eq!(degraded.output, "a\nb");
        assert!(!degraded.truncated);
        assert!(degraded.spilled.is_none());
        std::fs::remove_dir_all(&workspace).unwrap();
    }

    #[test]
    fn the_trailing_notice_regex_is_matched_without_a_regex_engine() {
        assert_eq!(trailing_notice("a\nb"), None);
        assert_eq!(trailing_notice("a\n... [x]"), Some((1, "\n... [x]")));
        assert_eq!(
            trailing_notice("a\n... [x]\n... [y]"),
            Some((1, "\n... [x]\n... [y]"))
        );
        // 段内含换行：只有最后一段能匹配
        assert_eq!(
            trailing_notice("a\n... [x\ny]\n... [z]"),
            Some((11, "\n... [z]"))
        );
        // 结尾不是 ] 就整体不匹配
        assert_eq!(trailing_notice("a\n... [x] tail"), None);
        assert_eq!(trailing_notice("a\n... []"), Some((1, "\n... []")));
    }
}
