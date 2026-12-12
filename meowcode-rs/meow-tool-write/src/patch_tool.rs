//! `apply_patch` 工具入口（对齐 `src/agent/tools.ts` 的 `apply_patch` case）。
//!
//! 解析 / 预校验 / 内存里套 hunk 全部走 `meow_patch::plan_patch`；这里只负责两件 Node 在
//! 工具层做的事：
//! 1. 把 `PatchError` 翻译成 `Patch not applied: …`，而路径越界 / 落盘失败这类**非**
//!    `PatchError` 原样抛给 `executeTool` 的最外层 `catch`；
//! 2. 落盘用 [`crate::atomic::write_text_atomic`]（`atomic-json.ts` 口径），而不是
//!    `meow_patch::apply_patch`——后者的 io 失败文案是 Rust 的 `io::Error` Display，
//!    模型看到的就是另一句话。
//!
//! 补丁预校验全部通过之后才写盘，所以「多文件里第二个文件失败」不会留下半成品。

use std::path::Path;

use serde_json::Value;

use meow_patch::{PatchKind, plan_patch};
use meow_store::js::trim_js;

use crate::atomic::write_text_bytes_atomic;
use crate::js::{field, js_string_or};
use crate::{ToolResult, io_error};

/// `apply_patch`。
pub fn apply_patch_tool(
    workspace: &Path,
    args: Option<&Value>,
    allow_outside_workspace: bool,
) -> Result<ToolResult, String> {
    let patch_text = js_string_or(field(args, "patch"), "");
    if trim_js(&patch_text).is_empty() {
        return Ok(ToolResult {
            output: "apply_patch requires patch.".to_owned(),
            ok: false,
        });
    }

    let planned = match plan_patch(workspace, &patch_text, allow_outside_workspace) {
        Ok(planned) => planned,
        Err(error) if error.is_patch_error() => {
            return Ok(ToolResult {
                output: format!("Patch not applied: {}", error.message()),
                ok: false,
            });
        }
        // 越界等非补丁问题：Node 里 `throw error` → 最外层 catch 原样回消息
        Err(error) => return Err(error.message().to_owned()),
    };

    for item in &planned {
        if item.kind == PatchKind::Delete {
            std::fs::remove_file(&item.file)
                .map_err(|error| io_error::message(&error, "unlink", &item.file))?;
        } else {
            let bytes =
                match meow_patch::encode_text(item.after.as_deref().unwrap_or(""), item.encoding) {
                    Ok(bytes) => bytes,
                    Err(message) => {
                        return Ok(ToolResult {
                            output: message,
                            ok: false,
                        });
                    }
                };
            write_text_bytes_atomic(&item.file, &bytes)?;
        }
    }

    // 顺序与 Node 一致：changed → added → deleted，且用的是补丁里写的原始路径
    let mut parts: Vec<String> = Vec::new();
    parts.extend(
        planned
            .iter()
            .filter(|item| item.kind == PatchKind::Update)
            .map(|item| format!("updated {}", item.target)),
    );
    parts.extend(
        planned
            .iter()
            .filter(|item| item.kind == PatchKind::Add)
            .map(|item| format!("added {}", item.target)),
    );
    parts.extend(
        planned
            .iter()
            .filter(|item| item.kind == PatchKind::Delete)
            .map(|item| format!("deleted {}", item.target)),
    );
    Ok(ToolResult {
        output: format!("Patch applied.\n{}", parts.join("\n")),
        ok: true,
    })
}
