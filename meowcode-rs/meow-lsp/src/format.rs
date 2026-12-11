//! 诊断文案（对齐 `src/lsp/format.ts`）。
//!
//! 逐字节契约：空格、换行、复数后缀、截断长度（UTF-16 码元）与 `displayPath` 的分隔符归一
//! 都和 Node 一样。行/列用 JS 数字写法（`1` 而不是 `1.0`）。

use crate::js::{collapse_js_whitespace, js_number_to_string, utf16_prefix};
use crate::path;
use crate::types::{LspDiagnostic, LspDiagnosticsResult, Severity};

/// 诊断列表的格式化结果。
#[derive(Debug, Clone, PartialEq)]
pub struct FormattedDiagnostics {
    pub lines: Vec<String>,
    pub kept: Vec<LspDiagnostic>,
    pub total: usize,
    pub errors: usize,
    pub warnings: usize,
    pub files: usize,
    pub omitted: usize,
}

#[derive(Debug, Clone, Copy)]
pub struct FormatOptions {
    pub max_total: usize,
    pub max_per_file: usize,
    pub max_message_chars: Option<usize>,
}

/// `displayPath`：工作区内用相对路径（分隔符归一成 `/`），否则用原路径。
fn display_path(workspace: &str, file: &str) -> String {
    let relative = path::relative(workspace, file);
    let chosen =
        if !relative.is_empty() && !relative.starts_with("..") && !path::is_absolute(&relative) {
            relative
        } else {
            file.to_owned()
        };
    chosen.split(path::sep()).collect::<Vec<_>>().join("/")
}

pub fn format_diagnostic_lines(
    diagnostics: &[LspDiagnostic],
    workspace: &str,
    options: FormatOptions,
) -> FormattedDiagnostics {
    let errors = diagnostics
        .iter()
        .filter(|item| item.severity == Severity::Error)
        .count();
    let warnings = diagnostics.len() - errors;

    let mut per_file: Vec<(String, usize)> = Vec::new();
    let mut kept: Vec<LspDiagnostic> = Vec::new();
    for item in diagnostics {
        if kept.len() >= options.max_total {
            break;
        }
        let count = per_file
            .iter()
            .find(|(file, _)| *file == item.file)
            .map(|(_, count)| *count)
            .unwrap_or(0);
        if count >= options.max_per_file {
            continue;
        }
        match per_file.iter_mut().find(|(file, _)| *file == item.file) {
            Some(slot) => slot.1 = count + 1,
            None => per_file.push((item.file.clone(), count + 1)),
        }
        kept.push(item.clone());
    }

    let max_chars = options.max_message_chars.unwrap_or(240);
    let lines = kept
        .iter()
        .map(|item| {
            // `item.code ? ... : ""`：空串算假值，字符串 "0" 算真值。
            let code = match &item.code {
                Some(code) if !code.is_empty() => format!(" {code}"),
                _ => String::new(),
            };
            let message = utf16_prefix(&collapse_js_whitespace(&item.message), max_chars);
            format!(
                "{}({},{}): {}{}: {}",
                display_path(workspace, &item.file),
                js_number_to_string(item.line),
                js_number_to_string(item.column),
                item.severity.as_str(),
                code,
                message
            )
        })
        .collect();

    let mut files: Vec<&str> = Vec::new();
    for item in diagnostics {
        if !files.contains(&item.file.as_str()) {
            files.push(item.file.as_str());
        }
    }

    let omitted = diagnostics.len() - kept.len();

    FormattedDiagnostics {
        lines,
        total: diagnostics.len(),
        kept,
        errors,
        warnings,
        files: files.len(),
        omitted,
    }
}

fn server_label(result: &LspDiagnosticsResult) -> String {
    if result.server_names.is_empty() {
        String::new()
    } else {
        format!(" ({})", result.server_names.join(", "))
    }
}

fn plural(count: usize, word: &str) -> String {
    format!("{count} {word}{}", if count == 1 { "" } else { "s" })
}

/// `formatToolDiagnostics`：agent 工具的最终输出。
pub fn format_tool_diagnostics(
    result: &LspDiagnosticsResult,
    workspace: &str,
    max_results: usize,
) -> String {
    if result.diagnostics.is_empty() {
        if let Some(unavailable) = &result.unavailable {
            return format!("[diagnostics] Unavailable: {unavailable}");
        }
        return format!(
            "[diagnostics] No errors or warnings{}.",
            server_label(result)
        );
    }

    let formatted = format_diagnostic_lines(
        &result.diagnostics,
        workspace,
        FormatOptions {
            max_total: max_results,
            max_per_file: 5usize.max(max_results.div_ceil(2)),
            max_message_chars: None,
        },
    );

    let header = format!(
        "[diagnostics] {}, {} in {}{}",
        plural(formatted.errors, "error"),
        plural(formatted.warnings, "warning"),
        plural(formatted.files, "file"),
        server_label(result)
    );

    let mut lines = vec![header];
    lines.extend(formatted.lines.iter().cloned());
    if formatted.omitted > 0 {
        lines.push(format!("... [{} more omitted]", formatted.omitted));
    }
    if let Some(unavailable) = &result.unavailable {
        lines.push(format!(
            "[diagnostics] Partially unavailable: {unavailable}"
        ));
    }
    lines.join("\n")
}

/// `formatLspFeedback`：写后验证用；无内容返回 `None`（Node 的 `null`）。
pub fn format_lsp_feedback(
    result: &LspDiagnosticsResult,
    workspace: &str,
    include: Option<&dyn Fn(&LspDiagnostic) -> bool>,
) -> Option<String> {
    let filtered: Vec<LspDiagnostic> = match include {
        Some(include) => result
            .diagnostics
            .iter()
            .filter(|item| include(item))
            .cloned()
            .collect(),
        None => result.diagnostics.clone(),
    };
    if filtered.is_empty() {
        return None;
    }

    let formatted = format_diagnostic_lines(
        &filtered,
        workspace,
        FormatOptions {
            max_total: 20,
            max_per_file: 5,
            max_message_chars: None,
        },
    );
    if formatted.lines.is_empty() {
        return None;
    }

    let mut lines = vec![format!(
        "--- lsp diagnostics: {}, {} in {}{} ---",
        plural(formatted.errors, "error"),
        plural(formatted.warnings, "warning"),
        plural(formatted.files, "file"),
        server_label(result)
    )];
    lines.extend(formatted.lines.iter().cloned());
    if formatted.omitted > 0 {
        lines.push(format!("... [{} more omitted]", formatted.omitted));
    }
    Some(lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn diagnostic(
        file: &str,
        line: f64,
        column: f64,
        severity: Severity,
        message: &str,
    ) -> LspDiagnostic {
        LspDiagnostic {
            file: file.to_owned(),
            line,
            column,
            severity,
            code: None,
            message: message.to_owned(),
            source: None,
        }
    }

    #[test]
    fn empty_result_reports_no_errors() {
        let result = LspDiagnosticsResult {
            server_names: vec!["fake".to_owned()],
            diagnostics: vec![],
            unavailable: None,
        };
        assert_eq!(
            format_tool_diagnostics(&result, "D:\\ws", 50),
            "[diagnostics] No errors or warnings (fake)."
        );
    }

    #[test]
    fn header_pluralizes_and_keeps_spacing() {
        let result = LspDiagnosticsResult {
            server_names: vec![],
            diagnostics: vec![diagnostic(
                "D:\\ws\\a.ts",
                1.0,
                2.0,
                Severity::Error,
                "boom",
            )],
            unavailable: None,
        };
        assert_eq!(
            format_tool_diagnostics(&result, "D:\\ws", 50),
            "[diagnostics] 1 error, 0 warnings in 1 file\na.ts(1,2): error: boom"
        );
    }

    #[test]
    fn messages_collapse_whitespace_and_clip_by_utf16_units() {
        let result = LspDiagnosticsResult {
            server_names: vec![],
            diagnostics: vec![diagnostic(
                "D:\\ws\\a.ts",
                1.0,
                1.0,
                Severity::Warning,
                "a\n\tb  c",
            )],
            unavailable: None,
        };
        let formatted = format_diagnostic_lines(
            &result.diagnostics,
            "D:\\ws",
            FormatOptions {
                max_total: 10,
                max_per_file: 5,
                max_message_chars: Some(3),
            },
        );
        assert_eq!(formatted.lines, vec!["a.ts(1,1): warning: a b"]);
    }
}
