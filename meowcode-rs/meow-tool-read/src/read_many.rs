//! `read_many`（对齐 `src/agent/tools.ts` 的 `readMany` / `overflowSection`）。
//!
//! 批量只读的价值不在「能并行」，而在：每个文件省掉一次 tool 消息包装、总预算公平分摊、
//! 给模型一个明确的批量入口——每省一次往返就省一次全上下文重发。

use std::collections::HashSet;
use std::path::Path;

use meow_context::estimate_tokens;
use meow_edit::{SliceOptions, slice_lines_for_model};
use meow_patch::read_text::read_text_file;
use meow_patch::text::ReadTextOutcome;
use meow_store::js::trim_js;
use meow_tool_core::{READ_MANY_MAX_PATHS, persist_tool_output};
use serde_json::Value;

use crate::image::IMAGE_MIME_BY_EXT;
use crate::jsutil::{node_basename, node_extname, number_or, number_to_string, or_fallback};
use crate::paths::{fs_error_message, resolve_tool_path};
use crate::read_file::token_cost;
use crate::read_state::ReadState;
use crate::result::{ReadRangeEntry, ToolResult};
use crate::text::text_file_problem;

/// 批量读的总 token 预算。
pub const MAX_READ_MANY_TOKENS: f64 = 4_000.0;
/// 单个文件的最低预算：低于这个数宁可跳过该文件（读了也是碎片）。
pub const READ_MANY_MIN_FILE_TOKENS: f64 = 600.0;

/// `options.readCoverage`：返回 true 表示该文件本会话已完整读过且没变，正文只给占位。
pub trait ReadCoverage {
    fn is_covered(&self, target: &str) -> bool;
}

impl<F> ReadCoverage for F
where
    F: Fn(&str) -> bool,
{
    fn is_covered(&self, target: &str) -> bool {
        self(target)
    }
}

/// `readMany` 的入参。
pub struct ReadManyOptions<'a> {
    pub workspace: &'a Path,
    /// 已经过 `Array.isArray` 判定；非数组时传空切片。
    pub raw_paths: &'a [Value],
    pub limit: Option<&'a Value>,
    pub allow_outside_workspace: bool,
    pub extra_read_roots: &'a [String],
    pub read_coverage: Option<&'a dyn ReadCoverage>,
}

fn is_image_extension(extension: &str) -> bool {
    IMAGE_MIME_BY_EXT.iter().any(|(key, _)| *key == extension)
}

/// 批量读的「预算已耗尽」分支：给头几行 + 全文落盘。
fn overflow_section(
    workspace: &Path,
    target: &str,
    file: &Path,
    remaining: f64,
    state: &mut ReadState,
) -> Result<String, String> {
    let fallback = format!(
        "=== {target} ===\n[skipped: output budget exhausted — use read_file for this path]"
    );
    let preview_budget = 600.0f64.min(remaining - 100.0);
    if preview_budget < 200.0 {
        return Ok(fallback);
    }
    let file_text = file.to_string_lossy().into_owned();
    let extension = node_extname(&file_text).to_lowercase();
    // 图片 / PDF 走 read_file 专用通道，批量切片会读成乱码
    if is_image_extension(&extension) || extension == ".pdf" {
        return Ok(fallback);
    }
    let read =
        read_text_file(file, true).map_err(|error| fs_error_message("open", &file_text, &error))?;
    let text = match read {
        ReadTextOutcome::Failed { reason, size } => {
            return Ok(format!(
                "=== {target} ===\n{}",
                text_file_problem(&node_basename(&file_text), reason, size).output()
            ));
        }
        ReadTextOutcome::Ok { file } => file,
    };
    state.record_read(file);
    let preview = slice_lines_for_model(
        &text.content,
        &SliceOptions {
            budget: preview_budget,
            cost: Some(&token_cost),
            start: None,
            max_lines: Some(20.0),
            omit_notes: false,
        },
    );
    let saved = persist_tool_output(workspace, "read_many", &text.content).ok();
    let rest = (preview.total - preview.last_line).max(0.0);
    let hint = match &saved {
        Some(saved) => format!(
            "... [{} more lines; full content saved to {saved} — read that path with read_file (offset/limit)]",
            number_to_string(rest)
        ),
        None => format!(
            "... [{} more lines; use read_file for this path]",
            number_to_string(rest)
        ),
    };
    Ok(format!("=== {target} ===\n{}\n{hint}", preview.text))
}

/// `readMany(...)`。
pub fn read_many(
    options: &ReadManyOptions<'_>,
    state: &mut ReadState,
) -> Result<ToolResult, String> {
    // 去重保序：重复路径只读一次，结果位置不变
    let mut seen: HashSet<String> = HashSet::new();
    let mut paths: Vec<String> = Vec::new();
    for raw in options.raw_paths {
        let value = match raw {
            Value::String(text) => trim_js(text).to_owned(),
            _ => String::new(),
        };
        if value.is_empty() || seen.contains(&value) {
            continue;
        }
        seen.insert(value.clone());
        paths.push(value);
        if paths.len() >= READ_MANY_MAX_PATHS {
            break;
        }
    }
    if paths.is_empty() {
        return Ok(ToolResult::ok_output(
            "read_many requires a non-empty \"paths\" array.",
            false,
        ));
    }

    let total_budget = MAX_READ_MANY_TOKENS - 200.0;
    // 公平分摊：每个文件预算 = 总预算 / 文件数；调用方显式 limit 会进一步收紧单文件行数
    let per_file_budget =
        READ_MANY_MIN_FILE_TOKENS.max((total_budget / paths.len() as f64).floor());
    let max_lines = or_fallback(number_or(options.limit, 0.0), 9_007_199_254_740_991.0).max(1.0);

    let mut sections: Vec<String> = Vec::new();
    let mut read_ranges: Vec<ReadRangeEntry> = Vec::new();
    let mut used = 0.0f64;
    // 归一化去重：./a.ts 与 a.ts 是同一个文件，不能读两遍
    let mut seen_files: HashSet<String> = HashSet::new();

    for target in &paths {
        let remaining = total_budget - used;
        let file = resolve_tool_path(
            options.workspace,
            target,
            options.allow_outside_workspace,
            options.extra_read_roots,
        )
        .ok();
        let name = node_basename(
            &file
                .as_ref()
                .map(|path| path.to_string_lossy().into_owned())
                .unwrap_or_else(|| target.clone()),
        );
        let Some(file) = file else {
            let section = format!("=== {target} ===\nError: path is outside the workspace.");
            used += estimate_tokens(&section, None);
            sections.push(section);
            continue;
        };
        let file_text = file.to_string_lossy().into_owned();
        // 去重放在预算判断之前：重复路径不该在「预算耗尽」分支被预览 + 落盘两次
        if seen_files.contains(&file_text) {
            continue;
        }
        seen_files.insert(file_text.clone());

        // 剩余预算不够再读一个文件：给头几行 + 全文落盘
        if !sections.is_empty() && remaining < READ_MANY_MIN_FILE_TOKENS {
            let section = overflow_section(options.workspace, target, &file, remaining, state)?;
            used += estimate_tokens(&section, None);
            sections.push(section);
            continue;
        }

        // 之前已完整读过且文件没变：正文不必再发一遍（省 token，不省 I/O）
        if let Some(coverage) = options.read_coverage {
            if coverage.is_covered(target) {
                let section = format!(
                    "=== {target} ===\n[already read in full earlier this session and unchanged — reuse that result]"
                );
                used += estimate_tokens(&section, None);
                sections.push(section);
                continue;
            }
        }

        let extension = node_extname(&file_text).to_lowercase();
        // 图片 / 二进制不在批量通道里处理：read_file 才有图片附加与缩图逻辑
        if is_image_extension(&extension) {
            let section =
                format!("=== {target} ===\n[image file — use read_file to attach it as a picture]");
            used += estimate_tokens(&section, None);
            sections.push(section);
            continue;
        }
        // PDF 同理：批量通道按行切片会读出乱码，必须走 read_file 的文本层通道
        if extension == ".pdf" {
            let section = format!(
                "=== {target} ===\n[PDF — use read_file with pages=\"1-20\" to extract its text layer]"
            );
            used += estimate_tokens(&section, None);
            sections.push(section);
            continue;
        }

        let read = read_text_file(&file, true)
            .map_err(|error| fs_error_message("open", &file_text, &error))?;
        let text = match read {
            ReadTextOutcome::Failed { reason, size } => {
                let section = format!(
                    "=== {target} ===\n{}",
                    text_file_problem(&name, reason, size).output()
                );
                used += estimate_tokens(&section, None);
                sections.push(section);
                continue;
            }
            ReadTextOutcome::Ok { file } => file,
        };
        // 登记逐文件读状态：之后 edit_file 才能判断「模型看到的版本是否最新」
        state.record_read(&file);

        let file_budget = per_file_budget.min(remaining);
        let slice = slice_lines_for_model(
            &text.content,
            &SliceOptions {
                budget: file_budget,
                cost: Some(&token_cost),
                start: None,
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
        let continuation = if slice.last_line < slice.total && !text.oversized {
            format!(
                "\n... [{} more lines; use read_file {target} offset={}]",
                number_to_string(slice.total - slice.last_line),
                number_to_string(slice.last_line + 1.0)
            )
        } else {
            String::new()
        };
        let section = format!(
            "=== {target} ===\n{}{continuation}{oversized_notice}",
            slice.text
        );
        // 预算按实际输出长度记账：估算值会让后续文件的可读空间漂移
        used += estimate_tokens(&section, None);
        sections.push(section);
        if slice.last_line >= 1.0 {
            read_ranges.push(ReadRangeEntry {
                path: target.clone(),
                start: 1.0,
                end: slice.last_line,
                total: slice.total,
            });
        }
    }

    // 头部按实际段落数算：文件级去重后 paths.length 可能大于真正读到的文件数
    // 注意 Node 原文是 `files://n`（源码笔误），逐字复刻
    let header = if sections.len() > 1 {
        format!("Read {} files://n", sections.len())
    } else {
        String::new()
    };
    let mut result = ToolResult::ok_output(format!("{header}{}", sections.join("\n\n")), true);
    if !read_ranges.is_empty() {
        result = result.with_read_ranges(read_ranges);
    }
    Ok(result)
}
