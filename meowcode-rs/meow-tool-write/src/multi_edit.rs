//! `multi_edit`（对齐 `src/agent/tools.ts` 的 `multiEdit`）。
//!
//! 一次调用改多处（可跨文件）：**第一阶段**所有文件的匹配与替换都在内存里完成，任一失败
//! 就一个字节都不写；**第二阶段**逐文件原子写，中途失败把已写的按逆序恢复原样——
//! 绝不留下"改了一半"的工作区。
//!
//! 两个容易写错的细节：
//! - 「无变化」的组直接跳过（`content === read.file.content`），所以 `plans` 可能比 `groups` 少；
//! - 两个不同的 `path` 写法（`a.txt` 与 `./a.txt`）是**两组**，各自基于同一份原文算 diff，
//!   后写的会覆盖先写的——这是 Node 的行为，契约照录，不"顺手修好"。

use std::path::{Path, PathBuf};

use serde_json::Value;

use meow_patch::{
    EditFailure, EditLevel, EditOutcome, MultiEditOutcome, ReadTextOutcome, TextEncoding,
    apply_text_edit, encode_text, read_multi_edit_groups, with_bom,
};

use crate::atomic::write_file_bytes_atomic;
use crate::hints::{edit_receipt, not_found_hint, not_unique_hint, text_file_problem};
use crate::read_state;
use crate::{ToolResult, basename, read_text, tool_result};

/// 第一阶段的产物：一个待写盘的文件。
struct Plan {
    file: PathBuf,
    name: String,
    target: String,
    before: String,
    bom: bool,
    encoding: TextEncoding,
    after: String,
    count: usize,
    level: EditLevel,
    stale: bool,
}

/// `multiEdit(workspace, input, allowOutsideWorkspace)`。
pub fn multi_edit(
    workspace: &Path,
    input: Option<&Value>,
    allow_outside_workspace: bool,
) -> Result<ToolResult, String> {
    let groups = match read_multi_edit_groups(input) {
        MultiEditOutcome::Groups(groups) => groups,
        MultiEditOutcome::Error(message) => {
            return Ok(ToolResult {
                output: message,
                ok: false,
            });
        }
    };

    let mut plans: Vec<Plan> = Vec::new();
    for group in &groups {
        let file =
            match meow_patch::resolve_tool_path(workspace, &group.path, allow_outside_workspace) {
                Ok(file) => file,
                Err(message) => {
                    return Ok(ToolResult {
                        output: format!("multi_edit aborted; nothing was written. {message}"),
                        ok: false,
                    });
                }
            };
        let name = basename(&file);
        let read = read_text(&file)?;
        let ReadTextOutcome::Ok { file: text } = &read else {
            let ReadTextOutcome::Failed { reason, size } = read else {
                unreachable!("上面已经判过不是 Ok");
            };
            return Ok(ToolResult {
                output: format!(
                    "multi_edit aborted; nothing was written. {}",
                    text_file_problem(&name, reason, size).output
                ),
                ok: false,
            });
        };

        let mut content = text.content.clone();
        let mut count = 0usize;
        // Set 的插入序：回执里要报「第一个非 exact 的级别」，不是最宽松的那个
        let mut levels: Vec<EditLevel> = Vec::new();
        for (index, edit) in group.edits.iter().enumerate() {
            let outcome = apply_text_edit(
                &content,
                &edit.old_string,
                &edit.new_string,
                edit.replace_all,
            );
            let (next, outcome_count, level) = match outcome {
                EditOutcome::Failed { reason, positions } => {
                    let detail = if reason == EditFailure::NotFound {
                        format!(
                            "oldString was not found.{}",
                            not_found_hint(&content, &edit.old_string)
                        )
                    } else {
                        format!(
                            "oldString is not unique.{}",
                            not_unique_hint(&content, &positions)
                        )
                    };
                    let where_ = if groups.len() > 1 {
                        format!("{} ", group.path)
                    } else {
                        String::new()
                    };
                    return Ok(ToolResult {
                        output: format!(
                            "multi_edit aborted at {where_}edit #{} of {}; nothing was written. {detail}",
                            index + 1,
                            group.edits.len()
                        ),
                        ok: false,
                    });
                }
                EditOutcome::Ok {
                    content,
                    level,
                    count,
                } => (content, count, level),
            };
            content = next;
            count += outcome_count;
            if !levels.contains(&level) {
                levels.push(level);
            }
        }
        if content == text.content {
            continue;
        }
        let level = levels
            .iter()
            .copied()
            .find(|item| *item != EditLevel::Exact)
            .unwrap_or(EditLevel::Exact);
        plans.push(Plan {
            stale: read_state::changed_since_read(&file),
            file,
            name,
            target: group.path.clone(),
            before: text.content.clone(),
            bom: text.bom,
            encoding: text.encoding,
            after: content,
            count,
            level,
        });
    }
    if plans.is_empty() {
        return Ok(tool_result(
            "multi_edit: the edits produced no changes.",
            true,
        ));
    }

    // 第二阶段：逐文件原子写。中途失败就把已写的恢复原样。
    let mut written: Vec<&Plan> = Vec::new();
    for plan in &plans {
        let next = match encode_text(&with_bom(&plan.after, plan.bom), plan.encoding) {
            Ok(bytes) => bytes,
            Err(message) => {
                let prefix = if written.is_empty() {
                    "multi_edit aborted; nothing was written."
                } else {
                    "multi_edit aborted after writing earlier files."
                };
                return Ok(ToolResult {
                    output: format!("{prefix} {message}"),
                    ok: false,
                });
            }
        };
        if let Err(message) = write_file_bytes_atomic(&plan.file, &next) {
            let mut restored: Vec<&str> = Vec::new();
            let mut failed_restore: Vec<&str> = Vec::new();
            for done in written.iter().rev() {
                let restore = encode_text(&with_bom(&done.before, done.bom), done.encoding)
                    .unwrap_or_default();
                match write_file_bytes_atomic(&done.file, &restore) {
                    Ok(()) => {
                        read_state::record_write(&done.file);
                        restored.push(&done.name);
                    }
                    Err(_) => failed_restore.push(&done.name),
                }
            }
            let rollback = if !failed_restore.is_empty() {
                format!(
                    "Rollback FAILED for {}; restore those files manually.",
                    failed_restore.join(", ")
                )
            } else if !restored.is_empty() {
                format!(
                    "Already-written files were restored ({}).",
                    restored.join(", ")
                )
            } else {
                "No files were written.".to_owned()
            };
            return Ok(ToolResult {
                output: format!(
                    "multi_edit failed while writing {}; nothing was left half-applied. {rollback} {message}",
                    plan.target
                ),
                ok: false,
            });
        }
        read_state::record_write(&plan.file);
        written.push(plan);
    }

    let stale: Vec<&str> = plans
        .iter()
        .filter(|plan| plan.stale)
        .map(|plan| plan.name.as_str())
        .collect();
    if plans.len() == 1 {
        let plan = &plans[0];
        let receipt = edit_receipt(
            &plan.name,
            &plan.before,
            &plan.after,
            plan.count,
            plan.level,
        );
        return Ok(tool_result(
            &if stale.is_empty() {
                receipt
            } else {
                format!(
                    "{receipt}\nNote: the file had changed on disk since your last read; the edits applied to the current content."
                )
            },
            true,
        ));
    }

    let mut lines: Vec<String> = vec![format!("multi_edit: {} files updated", plans.len())];
    for plan in &plans {
        lines.push(format!(
            "- {} ({} replacement{})",
            plan.target,
            plan.count,
            if plan.count == 1 { "" } else { "s" }
        ));
    }
    if !stale.is_empty() {
        lines.push(format!(
            "Note: {} had changed on disk since your last read; the edits applied to the current content.",
            stale.join(", ")
        ));
    }
    lines.push("Files are up to date; no need to re-read.".to_owned());
    Ok(tool_result(&lines.join("\n"), true))
}
