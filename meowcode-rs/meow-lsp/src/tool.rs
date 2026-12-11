//! agent 工具封装（对齐 `src/lsp/tool.ts`）。
//!
//! `ToolResult` 只取 `ok` / `output` 两个字段：LSP 工具从不产生图片/文档/视频，也不落盘。
//! 目录扫描与 `IGNORED_ENTRY_NAMES` 直接照 `src/agent/paths.ts` 复刻——两边必须是同一份视图。

use std::sync::OnceLock;

use serde_json::Value;

use crate::abort::AbortSignal;
use crate::config::{load_lsp_config, supported_extensions};
use crate::format::format_tool_diagnostics;
use crate::manager::{DiagnoseInput, get_lsp_manager};
use crate::path;

const MAX_SCAN_FILES: usize = 20;
const MAX_SCAN_DEPTH: usize = 6;

/// `IGNORED_ENTRY_NAMES`（`src/agent/paths.ts`）。
const IGNORED_ENTRY_NAMES: [&str; 15] = [
    ".git",
    ".hg",
    ".svn",
    ".meowcode",
    "node_modules",
    "dist",
    "build",
    "out",
    ".venv",
    "venv",
    "__pycache__",
    "target",
    ".next",
    ".turbo",
    ".cache",
];

/// `ToolResult` 的 LSP 子集。
#[derive(Debug, Clone, PartialEq)]
pub struct ToolResult {
    pub ok: bool,
    pub output: String,
}

pub struct DiagnosticsToolInput {
    pub workspace: String,
    pub target: String,
    pub max_results: Option<Value>,
    pub allow_outside_workspace: bool,
    pub signal: Option<AbortSignal>,
}

fn app_data_root() -> &'static str {
    static ROOT: OnceLock<String> = OnceLock::new();
    ROOT.get_or_init(|| {
        let home = std::env::var("USERPROFILE")
            .or_else(|_| std::env::var("HOME"))
            .unwrap_or_default();
        path::join(&[&home, ".meowcode"])
    })
}

/// `resolveToolPath`（不含 `extraRoots`：LSP 工具不传）。
fn resolve_tool_path(
    workspace: &str,
    target: &str,
    allow_outside_workspace: bool,
) -> Result<String, String> {
    if allow_outside_workspace {
        return Ok(path::resolve(&[workspace, target]));
    }
    match crate::config::resolve_within_workspace(workspace, target) {
        Ok(resolved) => Ok(resolved),
        Err(error) => {
            // 应用数据目录是可信根。
            let absolute = path::resolve(&[workspace, target]);
            if crate::config::is_within_workspace(app_data_root(), &absolute) {
                let real = crate::config::canonical_path_sync(&absolute);
                if crate::config::is_within_workspace(app_data_root(), &real) {
                    return Ok(real);
                }
            }
            Err(error)
        }
    }
}

fn collect_source_files(root: &str, extensions: &[String]) -> Vec<String> {
    let mut files: Vec<String> = Vec::new();
    visit(root, 0, extensions, &mut files);
    files
}

fn visit(dir: &str, depth: usize, extensions: &[String], files: &mut Vec<String>) {
    if files.len() >= MAX_SCAN_FILES || depth > MAX_SCAN_DEPTH {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    // readdir 的顺序在 Node 与 Rust 之间没有保证；按名字排序让目录扫描结果可复现。
    let mut names: Vec<(String, bool, bool)> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        names.push((name, kind.is_dir(), kind.is_file()));
    }
    names.sort_by(|left, right| left.0.cmp(&right.0));

    for (name, is_dir, is_file) in names {
        if files.len() >= MAX_SCAN_FILES {
            return;
        }
        if name.starts_with('.') || IGNORED_ENTRY_NAMES.contains(&name.as_str()) {
            continue;
        }
        let full = path::join(&[dir, &name]);
        if is_dir {
            visit(&full, depth + 1, extensions, files);
            continue;
        }
        if !is_file {
            continue;
        }
        let ext = path::extname(&name);
        let ext = ext.strip_prefix('.').unwrap_or(ext).to_lowercase();
        if extensions.contains(&ext) {
            files.push(full);
        }
    }
}

/// `clampMaxResults`：非数字/非有限值回 50，其余夹到 [1, 100]。
fn clamp_max_results(raw: Option<&Value>) -> usize {
    let Some(value) = raw.and_then(Value::as_f64) else {
        return 50;
    };
    if !value.is_finite() {
        return 50;
    }
    value.round().clamp(1.0, 100.0) as usize
}

pub async fn run_diagnostics_tool(input: DiagnosticsToolInput) -> ToolResult {
    let target = {
        let trimmed = crate::js::trim_js(&input.target);
        if trimmed.is_empty() {
            ".".to_owned()
        } else {
            trimmed.to_owned()
        }
    };

    let resolved = match resolve_tool_path(&input.workspace, &target, input.allow_outside_workspace)
    {
        Ok(resolved) => resolved,
        Err(message) => {
            return ToolResult {
                ok: false,
                output: message,
            };
        }
    };

    let Ok(stat) = std::fs::metadata(&resolved) else {
        return ToolResult {
            ok: false,
            output: format!("ENOENT: no such file or directory, stat '{resolved}'"),
        };
    };

    let config = load_lsp_config(&input.workspace).config;
    if config.disabled {
        return ToolResult {
            ok: true,
            output: "[diagnostics] LSP diagnostics are disabled by .meowcode/lsp.json.".to_owned(),
        };
    }

    let mut scanned_directory = false;
    let mut scanned_count = 0usize;
    let files: Vec<String> = if stat.is_dir() {
        scanned_directory = true;
        let files = collect_source_files(&resolved, &supported_extensions(&config));
        if files.is_empty() {
            return ToolResult {
                ok: true,
                output: "[diagnostics] No source files for a configured language server."
                    .to_owned(),
            };
        }
        scanned_count = files.len();
        files
    } else if stat.is_file() {
        vec![resolved.clone()]
    } else {
        return ToolResult {
            ok: false,
            output: format!("Not a file or directory: {target}"),
        };
    };

    let result = get_lsp_manager()
        .diagnose(DiagnoseInput {
            cwd: input.workspace.clone(),
            files,
            signal: input.signal.clone(),
            timeout_ms: Some(6_000.0),
        })
        .await;

    let capped = if scanned_directory && scanned_count >= MAX_SCAN_FILES {
        "\n[diagnostics] Directory scan capped at 20 files; pass a specific file for full coverage."
    } else {
        ""
    };

    ToolResult {
        ok: true,
        output: format!(
            "{}{capped}",
            format_tool_diagnostics(
                &result,
                &input.workspace,
                clamp_max_results(input.max_results.as_ref())
            )
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn clamps_max_results_like_node() {
        assert_eq!(clamp_max_results(None), 50);
        assert_eq!(clamp_max_results(Some(&json!("20"))), 50);
        assert_eq!(clamp_max_results(Some(&json!(0))), 1);
        assert_eq!(clamp_max_results(Some(&json!(250))), 100);
        assert_eq!(clamp_max_results(Some(&json!(20.6))), 21);
    }
}
