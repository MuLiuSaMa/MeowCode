//! `executeTool` 的只读分支（对齐 `src/agent/tools.ts` 的 switch）。
//!
//! 只覆盖 `list_dir` / `read_file` / `read_many` / `glob` / `grep` 五个只读工具；
//! 写类工具与视频 / PDF 属于其它 crate。未知工具名沿用 Node 的兜底文案，
//! 让模型看到与 Node 一样的「Unknown tool: x」。

use std::path::Path;

use serde_json::Value;

use crate::degrade::degrade_structured_output;
use crate::image::ShrinkImage;
use crate::jsutil::{js_string, js_string_coalesce};
use crate::list_dir::list_dir;
use crate::read_file::{PdfReader, ReadFileOptions, read_file};
use crate::read_many::{ReadCoverage, ReadManyOptions, read_many};
use crate::read_state::ReadState;
use crate::result::ToolResult;
use crate::search::{GrepOptions, search_glob, search_grep};

/// `ToolRunOptions` 里只读工具用得到的部分。
#[derive(Default)]
pub struct ToolRunOptions<'a> {
    /// 完全访问：允许工作区外的绝对路径。
    pub allow_outside_workspace: bool,
    /// 用户显式附加的根（工作区外也可读；只传给只读工具）。
    pub extra_read_roots: &'a [String],
    /// 当前模型是否接受图片。
    pub vision: bool,
    /// 模型是否接受 PDF 文档块。
    pub pdf_documents: bool,
    /// 超限图片的自动缩图器。
    pub shrink_image: Option<&'a dyn ShrinkImage>,
    /// 批量读的「已读」查询。
    pub read_coverage: Option<&'a dyn ReadCoverage>,
    /// PDF 通道的注入点（`meow-tool-media`）。
    pub pdf: Option<&'a dyn PdfReader>,
}

fn get<'a>(args: Option<&'a serde_json::Map<String, Value>>, key: &str) -> Option<&'a Value> {
    args.and_then(|args| args.get(key))
}

/// `executeTool(name, input, workspace, options)`。
///
/// 抛出的异常一律被 catch 成 `{ output: message, ok: false }`（Node 的 try/catch 语义）。
pub fn execute_tool(
    name: &str,
    input: &Value,
    workspace: &Path,
    options: &ToolRunOptions<'_>,
    state: &mut ReadState,
) -> ToolResult {
    let args = input.as_object();
    match run(name, args, workspace, options, state) {
        Ok(result) => result,
        Err(message) => ToolResult::output_ok(message, false),
    }
}

fn run(
    name: &str,
    args: Option<&serde_json::Map<String, Value>>,
    workspace: &Path,
    options: &ToolRunOptions<'_>,
    state: &mut ReadState,
) -> Result<ToolResult, String> {
    match name {
        "list_dir" => {
            let target = match get(args, "path") {
                Some(Value::String(text)) => text.as_str(),
                _ => ".",
            };
            list_dir(
                workspace,
                target,
                options.allow_outside_workspace,
                options.extra_read_roots,
            )
        }
        "read_file" => read_file(
            &ReadFileOptions {
                workspace,
                // `String(args.path)`：没传 path 时 Node 得到的是字符串 "undefined"
                target: &js_string(get(args, "path")),
                offset: get(args, "offset"),
                limit: get(args, "limit"),
                pages: get(args, "pages"),
                allow_outside_workspace: options.allow_outside_workspace,
                extra_read_roots: options.extra_read_roots,
                vision: options.vision,
                pdf_documents: options.pdf_documents,
                shrink_image: options.shrink_image,
                pdf: options.pdf,
            },
            state,
        ),
        "read_many" => {
            let raw_paths: &[Value] = match get(args, "paths") {
                Some(Value::Array(items)) => items.as_slice(),
                _ => &[],
            };
            read_many(
                &ReadManyOptions {
                    workspace,
                    raw_paths,
                    limit: get(args, "limit"),
                    allow_outside_workspace: options.allow_outside_workspace,
                    extra_read_roots: options.extra_read_roots,
                    read_coverage: options.read_coverage,
                },
                state,
            )
        }
        "glob" => {
            let target = match get(args, "path") {
                Some(Value::String(text)) => text.as_str(),
                _ => ".",
            };
            let result = search_glob(
                workspace,
                target,
                &js_string_coalesce(get(args, "pattern")),
                get(args, "maxResults"),
                options.allow_outside_workspace,
                options.extra_read_roots,
            )?;
            if !result.ok() {
                return Ok(result);
            }
            let degraded =
                degrade_structured_output(workspace, "glob", result.output(), result.spill_text());
            Ok(apply_degraded(result, degraded))
        }
        "grep" => {
            let target = match get(args, "path") {
                Some(Value::String(text)) => text.as_str(),
                _ => ".",
            };
            let result = search_grep(
                workspace,
                target,
                &js_string_coalesce(get(args, "pattern")),
                &GrepOptions {
                    fixed: get(args, "fixed"),
                    case_sensitive: get(args, "caseSensitive"),
                    context_lines: get(args, "contextLines"),
                    max_results: get(args, "maxResults"),
                },
                options.allow_outside_workspace,
                options.extra_read_roots,
            )?;
            if !result.ok() {
                return Ok(result);
            }
            let degraded =
                degrade_structured_output(workspace, "grep", result.output(), result.spill_text());
            Ok(apply_degraded(result, degraded))
        }
        _ => Ok(ToolResult::output_ok(
            format!("Unknown tool: {name}"),
            false,
        )),
    }
}

/// `{ ...result, output, truncated, ...(spilled) }`：output 被覆盖但位置不变，
/// `truncated` / `spilled` 追加在末尾（`spillText` 保留在原位）。
fn apply_degraded(mut result: ToolResult, degraded: crate::degrade::Degraded) -> ToolResult {
    result.set("output", Value::String(degraded.output));
    result.set("truncated", Value::Bool(degraded.truncated));
    result.set_opt("spilled", degraded.spilled.map(Value::String));
    result
}
