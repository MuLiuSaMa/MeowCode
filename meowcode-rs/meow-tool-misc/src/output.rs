//! 结构化搜索结果的降级（对齐 `src/agent/tools.ts` 的 `degradeStructuredOutput`）。
//!
//! 模型拿到落盘路径后可以用 `read_file` + offset 续读，不必重跑同一次搜索——
//! 重跑一次的成本（整个上下文重发）远高于读落盘文件。web_search / web_fetch 的正文
//! 都走这里：超过预算就头尾保留、完整结果落盘，并给一条可续读指针。

use std::path::Path;

use meow_context::estimate::estimate_tokens;
use meow_context::tool_budget::truncate_to_tokens;
use meow_tool_core::persist_tool_output;

/// 结构化搜索结果（grep / glob / web_*）超过这个预算就先落盘再降级。
pub const STRUCTURED_OUTPUT_TOKENS: f64 = 2_000.0;

/// 降级结果：正文（可能已截断）、是否截断、落盘的相对路径。
#[derive(Debug, Clone, PartialEq)]
pub struct Degraded {
    pub output: String,
    pub truncated: bool,
    pub spilled: Option<String>,
}

/// `output.match(/(\n\.\.\. \[[^\n]*\])+$/)`：尾部一条或多条 `... [...]` 提示行。
///
/// 提示行必须保留，否则模型不知道结果被截过。返回 (块起点, 块文本)。
fn trailing_notice(output: &str) -> Option<(usize, &str)> {
    const PREFIX: &str = "\n... [";
    let bytes = output.as_bytes();
    let mut end = output.len();
    let mut block_start = output.len();
    loop {
        if end == 0 || bytes[end - 1] != b']' {
            break;
        }
        // 片段以 `\n` 开头、中间不含 `\n`：起点必须是 end 之前的最后一个换行
        let Some(newline) = output[..end - 1].rfind('\n') else {
            break;
        };
        if end - 1 < newline + PREFIX.len() {
            break;
        }
        if !output[newline..].starts_with(PREFIX) {
            break;
        }
        if output[newline + PREFIX.len()..end - 1].contains('\n') {
            break;
        }
        block_start = newline;
        end = newline;
    }
    (block_start < output.len()).then(|| (block_start, &output[block_start..]))
}

/// `degradeStructuredOutput(workspace, tool, output, spillText?)`。
///
/// `spill_text` 是落盘时要写的完整文本；与 `output` 不同说明搜索层已经内联裁过
/// （`alreadyCapped`），此时即使正文在预算内也不能丢掉截断回执。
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
                "... [{omitted} of {total} tokens omitted; full result saved to {saved} — page it with read_file (offset/limit) instead of re-running this search]"
            ),
            None => {
                format!("... [{omitted} of {total} tokens omitted; narrow the pattern to see more]")
            }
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
    fn trailing_notice_finds_repeated_lines() {
        assert_eq!(trailing_notice("a\n... [x]"), Some((1, "\n... [x]")));
        assert_eq!(
            trailing_notice("a\n... [x]\n... [y]"),
            Some((1, "\n... [x]\n... [y]"))
        );
        assert_eq!(trailing_notice("a\n... [x] tail"), None);
        assert_eq!(trailing_notice("... [x]"), None);
        assert_eq!(trailing_notice("a\n...[x]"), None);
        assert_eq!(trailing_notice(""), None);
    }

    #[test]
    fn short_output_passes_through() {
        let dir = std::env::temp_dir().join("meow-misc-degrade-short");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let result =
            degrade_structured_output(&dir, "web_search", "short body", Some("short body"));
        assert_eq!(result.output, "short body");
        assert!(!result.truncated);
        assert!(result.spilled.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
