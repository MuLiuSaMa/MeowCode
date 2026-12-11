//! `list_dir`（对齐 `src/agent/tools.ts` 的 `listDir`）。
//!
//! 排序 / 预算 / 忽略名单三件事都是模型可见的行为：忽略名单决定它看不看得见 `node_modules`，
//! 预算决定它能不能一次看完整个目录——所以逐条照抄，不做「更聪明」的改写。

use std::collections::HashSet;
use std::path::Path;

use meow_context::estimate_tokens;
use meow_tool_core::persist_tool_output;

use crate::jsutil::node_basename;
use crate::paths::{fs_error_message, resolve_tool_path};
use crate::result::ToolResult;

/// 单次列举最多给多少条。
pub const MAX_LIST_ENTRIES: usize = 500;
/// 列举结果的 token 预算。
pub const MAX_LIST_DIR_TOKENS: f64 = 1_000.0;

/// 目录列举时跳过的条目名（构建产物 / 依赖 / VCS 内部目录）。
pub const IGNORED_ENTRY_NAMES: [&str; 15] = [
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

fn ignored_names() -> HashSet<&'static str> {
    IGNORED_ENTRY_NAMES.iter().copied().collect()
}

/// `listDir(workspace, target, allowOutsideWorkspace, extraReadRoots)`。
pub fn list_dir(
    workspace: &Path,
    target: &str,
    allow_outside_workspace: bool,
    extra_read_roots: &[String],
) -> Result<ToolResult, String> {
    let dir = resolve_tool_path(workspace, target, allow_outside_workspace, extra_read_roots)?;
    let read = std::fs::read_dir(&dir)
        .map_err(|error| fs_error_message("scandir", &dir.to_string_lossy(), &error))?;

    let ignored = ignored_names();
    // `dirent.isDirectory()` 不跟随符号链接：指向目录的软链会被算成 file
    let mut entries: Vec<(String, bool)> = Vec::new();
    for entry in read {
        let entry =
            entry.map_err(|error| fs_error_message("scandir", &dir.to_string_lossy(), &error))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if ignored.contains(name.as_str()) {
            continue;
        }
        let is_dir = entry
            .file_type()
            .map_err(|error| fs_error_message("scandir", &dir.to_string_lossy(), &error))?
            .is_dir();
        entries.push((name, is_dir));
    }

    let collator = crate::collate::base_sensitivity_collator();
    entries.sort_by(|left, right| collator.compare(&left.0, &right.0));

    let mut lines: Vec<String> = entries
        .iter()
        .map(|(name, is_dir)| format!("{} {name}", if *is_dir { "dir " } else { "file" }))
        .collect();
    if lines.is_empty() {
        lines.push("(empty)".to_owned());
    }

    let budget = MAX_LIST_DIR_TOKENS - 100.0;
    let mut shown = 0usize;
    let mut used = 0.0f64;
    for line in &lines {
        if shown >= MAX_LIST_ENTRIES || used + estimate_tokens(line, None) + 1.0 > budget {
            break;
        }
        used += estimate_tokens(line, None) + 1.0;
        shown += 1;
    }
    if shown == lines.len() {
        return Ok(ToolResult::output_ok(lines.join("\n"), true));
    }

    let full = lines.join("\n");
    let saved = persist_tool_output(workspace, "list_dir", &full).ok();
    let notice = match &saved {
        Some(saved) => format!(
            "\n... [truncated: showing first {shown} of {} entries; full list saved to {saved}]",
            lines.len()
        ),
        None => format!("\n... [truncated: {} more entries]", lines.len() - shown),
    };
    let output = format!("{}{notice}", lines[..shown].join("\n"));
    let mut result = ToolResult::output_ok(output, true);
    result.set_opt("spilled", saved.map(serde_json::Value::String));
    Ok(result)
}

/// 供外部复用的「忽略名单」判定（`run_code` 沙箱的 `meow.listDir` 用同一份视图）。
pub fn is_ignored_entry_name(name: &str) -> bool {
    IGNORED_ENTRY_NAMES.contains(&name)
}

/// `path.basename(file)` 的薄封装（工具输出里出现的是文件名而不是全路径）。
pub fn display_name(file: &Path) -> String {
    node_basename(&file.to_string_lossy())
}
