//! MeowCode 写类文件工具（对齐 `src/agent/tools.ts` 的 `executeTool` 写路径）。
//!
//! 覆盖的六个工具：
//!
//! | 工具          | 语义要点                                                       |
//! |---------------|----------------------------------------------------------------|
//! | `write_file`  | 新建 / 覆盖；沿用已有文件的行尾与 BOM；整文件重写护栏          |
//! | `edit_file`   | 逐级放宽匹配；多处匹配报错；`replaceAll`；回执片段             |
//! | `multi_edit`  | 分组 → 内存里全算完 → 逐文件原子写 → 失败回滚                  |
//! | `delete_file` | 只删文件（目录拒绝）；直接 `unlink`，没有回收站               |
//! | `move_file`   | 重命名 / 跨目录；`overwrite` 必须是严格 `true`                 |
//! | `apply_patch` | `*** Begin Patch` 语法；`PatchError` 文案；全部预校验通过才落盘 |
//!
//! 三个刻意的设计取舍（都来自 Node 源码，不是这里发明的）：
//! - **`executeTool` 的最外层 `catch` 把异常消息原样回给模型**，所以 io 错误文案也是契约，
//!   由 [`io_error`] 按 Node / libuv 的映射表还原；
//! - **读状态只提示不拦截**（[`read_state`]）：本地单会话单写者，硬拒只会把一次编辑变成两次往返；
//! - **`multi_edit` 的两组同文件不合并**：`a.txt` 与 `./a.txt` 各自基于同一份原文算 diff，
//!   后写的覆盖先写的——照录，不"顺手修好"。

pub mod atomic;
pub mod edit;
pub mod fs_ops;
pub mod hints;
pub mod io_error;
pub mod js;
pub mod mkdir;
pub mod multi_edit;
pub mod patch_tool;
pub mod read_state;
pub mod write;

use std::path::Path;

use serde::Serialize;
use serde_json::Value;

use meow_context::tool_budget::truncate_to_tokens;
use meow_patch::{ReadTextOutcome, read_text_file};

pub use edit::edit_file;
pub use fs_ops::{delete_file, move_file};
pub use hints::{edit_receipt, not_found_hint, not_unique_hint, rewrite_guard, text_file_problem};
pub use multi_edit::multi_edit;
pub use patch_tool::apply_patch_tool;
pub use write::write_file;

/// 工具输出按 token 预算，而不是字符（`MAX_OUTPUT_TOKENS`）。
pub const MAX_OUTPUT_TOKENS: f64 = 3_000.0;

/// `ToolResult`：写类工具只会产生 `output` / `ok` 两个字段。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ToolResult {
    pub output: String,
    pub ok: bool,
}

/// `ToolRunOptions` 里写路径真正用到的那一项。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ToolRunOptions {
    /// 完全访问模式：允许绝对路径访问工作区外（相对路径仍按工作区解析）。
    pub allow_outside_workspace: bool,
}

/// `toolResult(output, ok)`：超预算就头尾截断（`truncated` 字段写路径不用）。
pub fn tool_result(output: &str, ok: bool) -> ToolResult {
    let truncated = truncate_to_tokens(output, MAX_OUTPUT_TOKENS, None, None);
    ToolResult {
        output: truncated.text,
        ok,
    }
}

/// `path.basename(file)`。
pub(crate) fn basename(file: &Path) -> String {
    file.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// `readTextFile(file)`（写 / 编辑路径：`headOnly=false`，超过上限直接拒绝）。
pub(crate) fn read_text(file: &Path) -> Result<ReadTextOutcome, String> {
    read_text_file(file, false).map_err(|error| io_error::message(&error, "open", file))
}

/// `executeTool(name, input, workspace, options)` 的写类子集。
///
/// 返回 `Err` 表示工具内部抛了异常——由调用方决定怎么回；`execute_tool` 这里照 Node 的
/// 最外层 `catch` 转成 `{ output: message, ok: false }`。
pub fn execute_tool(
    name: &str,
    input: Option<&Value>,
    workspace: &Path,
    options: ToolRunOptions,
) -> ToolResult {
    let allow_outside = options.allow_outside_workspace;
    // `const args = (input ?? {}) as Record<string, unknown>`：非对象输入的字段一律是 undefined
    let args = input.filter(|value| !value.is_null());
    let outcome = match name {
        "write_file" => write_file(workspace, args, allow_outside),
        "edit_file" => edit_file(workspace, args, allow_outside),
        "multi_edit" => multi_edit(workspace, input, allow_outside),
        "delete_file" => delete_file(workspace, args, allow_outside),
        "move_file" => move_file(workspace, args, allow_outside),
        "apply_patch" => apply_patch_tool(workspace, args, allow_outside),
        _ => {
            return ToolResult {
                output: format!("Unknown tool: {name}"),
                ok: false,
            };
        }
    };
    match outcome {
        Ok(result) => result,
        Err(message) => ToolResult {
            output: message,
            ok: false,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// 临时目录本身可能经过 junction（Windows 的 Temp 常是软链），基准取真实路径。
    fn workspace(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("meow-write-lib-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::canonicalize(&dir).unwrap()
    }

    fn gbk_bytes(text: &str) -> Vec<u8> {
        meow_patch::encode_text(text, meow_patch::TextEncoding::Gb18030).expect("gbk encodable")
    }

    #[test]
    fn gbk_files_are_edited_and_written_back_in_gbk() {
        let dir = workspace("gbk");
        let file = dir.join("gbk.txt");
        std::fs::write(
            &file,
            gbk_bytes(
                "第一行
第二行
",
            ),
        )
        .unwrap();

        let edited = execute_tool(
            "edit_file",
            Some(&serde_json::json!({
                "path": "gbk.txt",
                "oldString": "第二行",
                "newString": "改过的行"
            })),
            &dir,
            ToolRunOptions::default(),
        );
        assert!(edited.ok, "{}", edited.output);
        assert_eq!(
            std::fs::read(&file).unwrap(),
            gbk_bytes(
                "第一行
改过的行
"
            ),
            "编辑必须按原 GBK 编码写回"
        );

        let rewritten = execute_tool(
            "write_file",
            Some(&serde_json::json!({
                "path": "gbk.txt",
                "content": "整份重写
还是 GBK
"
            })),
            &dir,
            ToolRunOptions::default(),
        );
        assert!(rewritten.ok, "{}", rewritten.output);
        assert_eq!(
            std::fs::read(&file).unwrap(),
            gbk_bytes(
                "整份重写
还是 GBK
"
            )
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn gbk_files_survive_apply_patch() {
        let dir = workspace("gbk-patch");
        let file = dir.join("gbk.txt");
        std::fs::write(
            &file,
            gbk_bytes(
                "旧行
保留
",
            ),
        )
        .unwrap();
        let patch = "*** Begin Patch
*** Update File: gbk.txt
@@
-旧行
+新行
*** End Patch";
        let result = execute_tool(
            "apply_patch",
            Some(&serde_json::json!({ "patch": patch })),
            &dir,
            ToolRunOptions::default(),
        );
        assert!(result.ok, "{}", result.output);
        assert_eq!(
            std::fs::read(&file).unwrap(),
            gbk_bytes(
                "新行
保留
"
            )
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unknown_tools_are_reported_verbatim() {
        let dir = workspace("unknown");
        let result = execute_tool("nope", None, &dir, ToolRunOptions::default());
        assert_eq!(result.output, "Unknown tool: nope");
        assert!(!result.ok);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn escaping_the_workspace_surfaces_the_resolver_message() {
        let dir = workspace("escape");
        let result = execute_tool(
            "write_file",
            Some(&serde_json::json!({ "path": "../x.txt", "content": "hi" })),
            &dir,
            ToolRunOptions::default(),
        );
        assert_eq!(result.output, "Path is outside the workspace: ../x.txt");
        assert!(!result.ok);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_new_file_reports_created_with_its_byte_count() {
        let dir = workspace("created");
        let result = execute_tool(
            "write_file",
            Some(&serde_json::json!({ "path": "a.txt", "content": "héllo\n" })),
            &dir,
            ToolRunOptions::default(),
        );
        assert_eq!(
            result.output,
            "Created a.txt (7 bytes)\nFile is up to date; no need to re-read."
        );
        assert!(result.ok);
        assert_eq!(
            std::fs::read(dir.join("a.txt")).unwrap(),
            "héllo\n".as_bytes()
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn oversized_outputs_are_truncated_to_the_token_budget() {
        let long = "x".repeat(40_000);
        let result = tool_result(&long, true);
        assert!(result.output.len() < long.len());
        assert!(result.output.contains("... [truncated "));
    }
}
