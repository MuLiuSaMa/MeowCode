//! `write_file`（对齐 `src/agent/tools.ts` 的 `writeFile`）。
//!
//! 覆盖已有文件时沿用它的行尾与 BOM：否则整文件重写会把 CRLF 仓库变成全文件 diff。
//! 整文件重写还有一道护栏（[`crate::hints::rewrite_guard`]）——保留大部分旧行时，
//! `edit_file` 便宜一个数量级，拦一次比让模型重发一遍全文划算。

use std::path::Path;

use serde_json::Value;

use meow_patch::{ReadTextOutcome, TextFailure, encode_text, shape_for_write};

use crate::atomic::write_file_bytes_atomic;
use crate::hints::{rewrite_guard, text_file_problem};
use crate::js::{field, js_string, js_string_or, js_truthy};
use crate::mkdir::mkdir_recursive;
use crate::read_state;
use crate::{ToolResult, basename, read_text, tool_result};

/// `writeFile(workspace, target, content, allowOutsideWorkspace, force)`。
pub fn write_file(
    workspace: &Path,
    args: Option<&Value>,
    allow_outside_workspace: bool,
) -> Result<ToolResult, String> {
    // Node 用 `String(args.path)`（不是 `?? ""`）：缺字段时目标字面量就是 "undefined"
    let target = js_string(field(args, "path"));
    let content = js_string_or(field(args, "content"), "");
    let force = js_truthy(field(args, "force"));

    let file = meow_patch::resolve_tool_path(workspace, &target, allow_outside_workspace)?;
    let name = basename(&file);

    let existing = read_text(&file)?;
    let existing_file = match &existing {
        ReadTextOutcome::Ok { file } => Some(file),
        ReadTextOutcome::Failed { reason, size } => {
            if *reason != TextFailure::Missing {
                return Ok(text_file_problem(&name, *reason, *size));
            }
            None
        }
    };

    if let Some(existing_file) = existing_file {
        if !force {
            if let Some(guard) = rewrite_guard(&name, &existing_file.content, &content) {
                return Ok(ToolResult {
                    output: guard,
                    ok: false,
                });
            }
        }
    }

    let next = shape_for_write(&content, existing_file);
    let encoding = existing_file.map(|file| file.encoding).unwrap_or_default();
    let encoded = match encode_text(&next, encoding) {
        Ok(bytes) => bytes,
        Err(message) => {
            return Ok(ToolResult {
                output: message,
                ok: false,
            });
        }
    };
    let parent = file.parent().unwrap_or_else(|| Path::new("."));
    mkdir_recursive(parent)?;
    write_file_bytes_atomic(&file, &encoded)?;
    read_state::record_write(&file);

    let bytes = encoded.len();
    let head = if existing_file.is_some() {
        format!("Wrote {name} ({bytes} bytes)")
    } else {
        format!("Created {name} ({bytes} bytes)")
    };
    Ok(tool_result(
        &format!("{head}\nFile is up to date; no need to re-read."),
        true,
    ))
}
