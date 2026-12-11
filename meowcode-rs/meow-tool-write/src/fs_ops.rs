//! `delete_file` / `move_file`（对齐 `src/agent/tools.ts` 的两个 case）。
//!
//! 这两个工具**不走**原子写、也**不刷新读状态**（Node 里就没有 `recordWrite`），所以它们
//! 抛出来的 io 错误会原样落到 `executeTool` 的最外层 `catch`，文案由
//! [`crate::io_error`] 负责对齐。
//!
//! 回收站语义：没有——Node 直接 `fs.unlink` / `fs.rename`，"回收站"只在桌面端的删除确认
//! 弹窗里，不在这条执行路径上。

use std::path::Path;

use serde_json::Value;

use crate::js::{field, js_string_or};
use crate::mkdir::mkdir_recursive;
use crate::{ToolResult, io_error};

/// `delete_file`：只删文件，目录直接拒绝。
pub fn delete_file(
    workspace: &Path,
    args: Option<&Value>,
    allow_outside_workspace: bool,
) -> Result<ToolResult, String> {
    let target = js_string_or(field(args, "path"), "").trim().to_owned();
    if target.is_empty() {
        return Ok(ToolResult {
            output: "delete_file requires path.".to_owned(),
            ok: false,
        });
    }
    let file = meow_patch::resolve_tool_path(workspace, &target, allow_outside_workspace)?;
    // lstat：软链接本身算「一个文件」，不跟随
    let stat = std::fs::symlink_metadata(&file)
        .map_err(|error| io_error::message(&error, "lstat", &file))?;
    if stat.is_dir() {
        return Ok(ToolResult {
            output: "delete_file only deletes files; directories are not supported.".to_owned(),
            ok: false,
        });
    }
    std::fs::remove_file(&file).map_err(|error| io_error::message(&error, "unlink", &file))?;
    Ok(ToolResult {
        output: format!("Deleted {target}."),
        ok: true,
    })
}

/// `move_file`：重命名 / 跨目录移动；`overwrite` 必须是**严格**的 `true`。
pub fn move_file(
    workspace: &Path,
    args: Option<&Value>,
    allow_outside_workspace: bool,
) -> Result<ToolResult, String> {
    let from = js_string_or(field(args, "from"), "").trim().to_owned();
    let to = js_string_or(field(args, "to"), "").trim().to_owned();
    if from.is_empty() || to.is_empty() {
        return Ok(ToolResult {
            output: "move_file requires from and to.".to_owned(),
            ok: false,
        });
    }
    let source = meow_patch::resolve_tool_path(workspace, &from, allow_outside_workspace)?;
    let destination = meow_patch::resolve_tool_path(workspace, &to, allow_outside_workspace)?;
    // 两侧都已 realpath，同一个文件的不同写法在这里收敛成同一条路径
    if source == destination {
        return Ok(ToolResult {
            output: "move_file source and destination are the same path.".to_owned(),
            ok: false,
        });
    }
    let stat = std::fs::symlink_metadata(&source)
        .map_err(|error| io_error::message(&error, "lstat", &source))?;
    if stat.is_dir() {
        return Ok(ToolResult {
            output: "move_file only moves files; directories are not supported.".to_owned(),
            ok: false,
        });
    }
    let existing = std::fs::symlink_metadata(&destination).ok();
    // `args.overwrite !== true`：字符串 "true" 不算允许覆盖
    let overwrite = matches!(field(args, "overwrite"), Some(Value::Bool(true)));
    if existing.is_some() && !overwrite {
        return Ok(ToolResult {
            output: format!("{to} already exists; pass overwrite=true to replace it."),
            ok: false,
        });
    }

    let parent = destination.parent().unwrap_or_else(|| Path::new("."));
    mkdir_recursive(parent)?;
    if existing.is_some() {
        std::fs::remove_file(&destination)
            .map_err(|error| io_error::message(&error, "unlink", &destination))?;
    }
    match std::fs::rename(&source, &destination) {
        Ok(()) => {}
        Err(error) => {
            // 跨卷（EXDEV）才退回 copy + unlink；其它错误照旧抛
            if !is_cross_device(&error) {
                return Err(io_error::message_pair(
                    &error,
                    "rename",
                    &source,
                    &destination,
                ));
            }
            std::fs::copy(&source, &destination).map_err(|error| {
                io_error::message_pair(&error, "copyfile", &source, &destination)
            })?;
            std::fs::remove_file(&source)
                .map_err(|error| io_error::message(&error, "unlink", &source))?;
        }
    }
    Ok(ToolResult {
        output: format!("Moved {from} \u{2192} {to}."),
        ok: true,
    })
}

/// Node 只在 `error.code === "EXDEV"` 时走 copy + unlink 兜底。
fn is_cross_device(error: &std::io::Error) -> bool {
    #[cfg(windows)]
    {
        // ERROR_NOT_SAME_DEVICE
        error.raw_os_error() == Some(17)
    }
    #[cfg(not(windows))]
    {
        // EXDEV
        error.raw_os_error() == Some(18)
    }
}
