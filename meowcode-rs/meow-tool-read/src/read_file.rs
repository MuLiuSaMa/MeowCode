//! `read_file`（对齐 `src/agent/tools.ts` 的 `readFile`）。
//!
//! 三条通道：图片（按扩展名 + `vision` 直接附件）、文本（按行切片）、超长文件
//! （头尾预览 + 全文落盘）。PDF 由 `meow-tool-media` 负责，这里只留注入点——
//! 未注入时按普通文本读（真实 PDF 会命中二进制提示），这是与 Node 的唯一刻意偏差。

use std::path::{Path, PathBuf};

use meow_context::estimate_tokens;
use meow_edit::{SliceOptions, slice_lines_for_model};
use meow_patch::read_text::read_text_file;
use meow_patch::text::ReadTextOutcome;
use meow_tool_core::persist_tool_output;
use serde_json::Value;

use crate::image::{
    MAX_IMAGE_BYTES, ShrinkImage, attach_oversized_image, base64_standard, image_mime_for,
    try_long_edge_shrink,
};
use crate::jsutil::{node_basename, node_extname, number_or, number_to_string, or_fallback};
use crate::paths::{fs_error_message, is_inside_tool_output, resolve_tool_path};
use crate::read_state::ReadState;
use crate::result::{ReadRange, ToolImage, ToolResult};
use crate::text::{split_lines, text_file_problem};

/// 单次读取的最大行数（调用方没给 `limit` 时）。
pub const MAX_READ_LINES: f64 = 400.0;
/// 超长文件落盘阈值：超过这个预算且一屏读不完时，只内联头尾预览、全文落盘。
pub const READ_SAVE_THRESHOLD_TOKENS: f64 = 2_000.0;
pub const READ_HEAD_PREVIEW_LINES: f64 = 100.0;
pub const READ_TAIL_PREVIEW_LINES: f64 = 40.0;
pub const READ_TAIL_PREVIEW_TOKENS: f64 = 800.0;
/// 单次 `read_file` 的 token 预算。
pub const MAX_READ_TOKENS: f64 = 4_000.0;

/// `sliceLinesForModel` 的 cost：`estimateTokens`（与 @文件注入同一口径）。
pub fn token_cost(text: &str) -> f64 {
    estimate_tokens(text, None)
}

/// PDF 读取请求（交给 `meow-tool-media` 的注入实现）。
pub struct PdfRequest<'a> {
    pub workspace: &'a Path,
    pub file: &'a Path,
    pub name: &'a str,
    pub pages: Option<&'a str>,
    pub pdf_documents: bool,
}

/// PDF 通道的注入点。
pub trait PdfReader {
    fn read_pdf(&self, request: &PdfRequest<'_>) -> ToolResult;
}

/// `readFile` 的入参。
pub struct ReadFileOptions<'a> {
    pub workspace: &'a Path,
    pub target: &'a str,
    pub offset: Option<&'a Value>,
    pub limit: Option<&'a Value>,
    /// PDF 页范围表达式（只在 PDF 通道里生效）。
    pub pages: Option<&'a Value>,
    pub allow_outside_workspace: bool,
    pub extra_read_roots: &'a [String],
    pub vision: bool,
    pub pdf_documents: bool,
    pub shrink_image: Option<&'a dyn ShrinkImage>,
    pub pdf: Option<&'a dyn PdfReader>,
}

/// `readFile(...)`：`Err` 只来自路径越界等会抛的分支（由 `executeTool` 的 catch 转成结果）。
pub fn read_file(
    options: &ReadFileOptions<'_>,
    state: &mut ReadState,
) -> Result<ToolResult, String> {
    let workspace = options.workspace;
    let file: PathBuf = resolve_tool_path(
        workspace,
        options.target,
        options.allow_outside_workspace,
        options.extra_read_roots,
    )?;
    let file_text = file.to_string_lossy().into_owned();
    let name = node_basename(&file_text);

    // PDF 走独立的文本层通道：不进「按行切片」的文本路径（二进制会被读成乱码）
    if node_extname(&file_text).to_lowercase() == ".pdf" {
        if let Some(pdf) = options.pdf {
            return Ok(pdf.read_pdf(&PdfRequest {
                workspace,
                file: &file,
                name: &name,
                pages: options.pages.and_then(Value::as_str),
                pdf_documents: options.pdf_documents,
            }));
        }
    }

    if let Some(image_mime) = image_mime_for(&file) {
        if options.vision {
            let info = std::fs::metadata(&file).ok().filter(|info| info.is_file());
            let Some(info) = info else {
                return Ok(ToolResult::ok_output(
                    format!("File not found: {name}"),
                    false,
                ));
            };
            if info.len() > MAX_IMAGE_BYTES {
                return Ok(attach_oversized_image(
                    &file,
                    &name,
                    image_mime,
                    info.len(),
                    options.shrink_image,
                ));
            }
            // 体积没超限也可能边长很大（4K 截图压得很小）：按长边再问一次缩图器
            if let Some(result) =
                try_long_edge_shrink(&file, &name, image_mime, options.shrink_image)
            {
                return Ok(result);
            }
            let bytes = std::fs::read(&file)
                .map_err(|error| fs_error_message("open", &file_text, &error))?;
            return Ok(ToolResult::ok_output(
                format!(
                    "Image {name} ({image_mime}, {} bytes) is attached. Look at it directly.",
                    number_to_string(info.len() as f64)
                ),
                true,
            )
            .with_images(vec![ToolImage {
                data: base64_standard(&bytes),
                mime_type: image_mime.to_owned(),
            }]));
        }
    }

    let read = read_text_file(&file, true)
        .map_err(|error| fs_error_message("open", &file_text, &error))?;
    let text = match read {
        ReadTextOutcome::Failed { reason, size } => {
            return Ok(text_file_problem(&name, reason, size));
        }
        ReadTextOutcome::Ok { file } => file,
    };
    // 登记「模型看过这一版」，后续编辑才能判断文件是否被外部改动
    state.record_read(&file);

    let start = or_fallback(number_or(options.offset, 1.0), 1.0).max(1.0);
    let max_lines = or_fallback(number_or(options.limit, MAX_READ_LINES), MAX_READ_LINES).max(1.0);
    // 与 @文件注入共用切片器：两条通道给模型的格式必须一致
    let slice = slice_lines_for_model(
        &text.content,
        &SliceOptions {
            budget: MAX_READ_TOKENS - 300.0,
            cost: Some(&token_cost),
            start: Some(start),
            max_lines: Some(max_lines),
            omit_notes: false,
        },
    );
    let oversized_notice = if text.oversized {
        format!(
            "\n... [file is {} bytes; only the first {} were read]",
            number_to_string(text.size as f64),
            number_to_string(meow_patch::text::MAX_TEXT_BYTES as f64)
        )
    } else {
        String::new()
    };

    // 超长文件且一屏读不完：头尾预览 + 全文落盘。
    // 读的本来就是落盘产物时不再落第二份：否则「读产物 → 生成新产物」会自我增殖
    if !is_inside_tool_output(workspace, &file)
        && estimate_tokens(&text.content, None) > READ_SAVE_THRESHOLD_TOKENS
        && slice.shown < slice.total
    {
        let saved = persist_tool_output(workspace, "read_file", &text.content).ok();
        let lines = split_lines(&text.content);
        let total = slice.total;
        let tail_start = (total - READ_TAIL_PREVIEW_LINES + 1.0).max(1.0);
        let tail_from = (tail_start as usize).saturating_sub(1);
        let tail_text = lines
            .get(tail_from..)
            .unwrap_or_default()
            .iter()
            .enumerate()
            .map(|(index, line)| format!("{}: {line}", number_to_string(tail_start + index as f64)))
            .collect::<Vec<_>>()
            .join("\n");
        // 尾部预览只保留最后若干 token：尾部也可能有超长行（压缩过的构建产物）
        let tail = meow_context::tool_budget::truncate_to_tokens(
            &tail_text,
            READ_TAIL_PREVIEW_TOKENS,
            Some(0.0),
            None,
        )
        .text;
        // 头段预算 = 总预算 - 尾段实际占用，保证头尾加起来不超过单次工具输出上限
        let head_budget =
            (MAX_READ_TOKENS - 300.0 - estimate_tokens(&tail, None) - 200.0).max(500.0);
        let head = slice_lines_for_model(
            &text.content,
            &SliceOptions {
                budget: head_budget,
                cost: Some(&token_cost),
                start: Some(start),
                // 尊重调用方显式给的 limit；默认情形才用 100 行预览
                max_lines: Some(max_lines.min(READ_HEAD_PREVIEW_LINES)),
                omit_notes: true,
            },
        );

        let mut result = if tail_start <= head.last_line {
            // 头段已经覆盖到文件末尾（例如模型明确从靠后位置开始读），不重复给尾段
            let suffix = match &saved {
                Some(saved) => format!("\n... [full content of {name} saved to {saved}]"),
                None => String::new(),
            };
            ToolResult::output_ok(format!("{}{oversized_notice}{suffix}", head.text), true)
        } else {
            let omitted = tail_start - head.last_line - 1.0;
            let hint = match &saved {
                Some(saved) => format!(
                    "\n... [{} lines omitted; full content of {name} saved to {saved} — read that path with read_file (offset/limit) to page through]",
                    number_to_string(omitted)
                ),
                None => format!(
                    "\n... [{} lines omitted; use offset={} to continue]",
                    number_to_string(omitted),
                    number_to_string(head.last_line + 1.0)
                ),
            };
            ToolResult::output_ok(
                format!("{}{hint}\n{tail}{oversized_notice}", head.text),
                true,
            )
        };
        // 头尾预览不是连续区间，只登记头段：区间去重宁可少算，不能把没给过的行算成已读
        result.set(
            "readRange",
            ReadRange {
                start,
                end: head.last_line,
                total,
            }
            .to_value(),
        );
        result.set_opt("spilled", saved.map(Value::String));
        return Ok(result);
    }

    let output = if text.oversized {
        format!("{}{oversized_notice}", slice.text)
    } else {
        slice.text.clone()
    };
    Ok(
        ToolResult::output_ok(output, true).with_read_range(ReadRange {
            start,
            end: slice.last_line,
            total: slice.total,
        }),
    )
}
