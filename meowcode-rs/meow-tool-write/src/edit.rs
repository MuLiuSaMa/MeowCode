//! `edit_file`（对齐 `src/agent/tools.ts` 的 `editFile`）。
//!
//! 匹配分级在 `meow-patch` 里（`locate_all` / `apply_text_edit`），这里只负责把结果翻译成
//! 回给模型的文案：not-found 给最近似行、not-unique 给全部命中行号、成功给改动片段与
//! "不用再读"。文件被外部改过时多带一句提示——只提示不拦截，理由见 [`crate::read_state`]。

use std::path::Path;

use serde_json::Value;

use meow_patch::{
    EditFailure, EditOutcome, ReadTextOutcome, apply_text_edit, encode_text, with_bom,
};

use crate::atomic::write_file_bytes_atomic;
use crate::hints::{edit_receipt, not_found_hint, not_unique_hint, text_file_problem};
use crate::js::{field, js_string, js_string_or, js_truthy};
use crate::read_state;
use crate::{ToolResult, basename, read_text, tool_result};

/// `editFile(workspace, target, oldString, newString, allowOutsideWorkspace, replaceAll)`。
pub fn edit_file(
    workspace: &Path,
    args: Option<&Value>,
    allow_outside_workspace: bool,
) -> Result<ToolResult, String> {
    let target = js_string(field(args, "path"));
    let old_string = js_string_or(field(args, "oldString"), "");
    let new_string = js_string_or(field(args, "newString"), "");
    let replace_all = js_truthy(field(args, "replaceAll"));

    let file = meow_patch::resolve_tool_path(workspace, &target, allow_outside_workspace)?;
    let name = basename(&file);

    let read = read_text(&file)?;
    let ReadTextOutcome::Ok { file: text } = &read else {
        let ReadTextOutcome::Failed { reason, size } = read else {
            unreachable!("上面已经判过不是 Ok");
        };
        return Ok(text_file_problem(&name, reason, size));
    };

    // 必须在写之前取：写完再判就永远不 stale 了
    let stale = read_state::changed_since_read(&file);

    let outcome = apply_text_edit(&text.content, &old_string, &new_string, replace_all);
    let (content, count, level) = match outcome {
        EditOutcome::Failed { reason, positions } => {
            let output = if reason == EditFailure::NotFound {
                format!(
                    "oldString was not found in {name}.{}",
                    not_found_hint(&text.content, &old_string)
                )
            } else {
                format!(
                    "oldString is not unique in {name}.{}",
                    not_unique_hint(&text.content, &positions)
                )
            };
            return Ok(ToolResult { output, ok: false });
        }
        EditOutcome::Ok {
            content,
            level,
            count,
        } => (content, count, level),
    };

    let shaped = with_bom(&content, text.bom);
    let encoded = match encode_text(&shaped, text.encoding) {
        Ok(bytes) => bytes,
        Err(message) => {
            return Ok(ToolResult {
                output: message,
                ok: false,
            });
        }
    };
    write_file_bytes_atomic(&file, &encoded)?;
    read_state::record_write(&file);

    let receipt = edit_receipt(&name, &text.content, &content, count, level);
    Ok(tool_result(
        &if stale {
            format!(
                "{receipt}\nNote: the file had changed on disk since your last read; the edit applied to the current content."
            )
        } else {
            receipt
        },
        true,
    ))
}
