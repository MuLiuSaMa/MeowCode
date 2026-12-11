//! 审批：工具门禁、审批事件与条目、写类工具的预览 diff。
//!
//! 对齐 `runtime.ts` 的 `APPROVAL_TOOLS` / `registerApproval` / `settleApproval` 与
//! `diff.ts` 的 `previewDiff`。审批决策由宿主给（[`crate::turn::TurnHost::approve`]），
//! 这里只负责「什么时候问、问什么、问完写什么」。

use std::path::{Component, Path, PathBuf};

use serde_json::Value;

use meow_events::MeowEvent;
use meow_patch::{
    EditOutcome, MultiEditItem, MultiEditOutcome, ReadTextOutcome, TextFailure, TextFile,
    apply_text_edit, plan_patch, read_multi_edit_groups, read_text_file, resolve_tool_path,
    shape_for_write, with_bom,
};
use meow_tool_write::js::{js_string_or, js_truthy};

/// 必须走审批的工具（`runtime.ts:362` 的 `APPROVAL_TOOLS`）。
pub const APPROVAL_TOOLS: [&str; 7] = [
    "write_file",
    "edit_file",
    "multi_edit",
    "delete_file",
    "move_file",
    "apply_patch",
    "run_command",
];

/// 该工具是否需要审批（`requiresApproval`；浏览器工具与动态工具在宿主侧另算）。
pub fn requires_approval(tool: &str) -> bool {
    APPROVAL_TOOLS.contains(&tool)
}

/// 一次审批请求（`PendingApproval` 里与事件/条目相关的字段）。
#[derive(Debug, Clone, PartialEq)]
pub struct ApprovalRequest {
    pub call_id: String,
    pub session_id: String,
    pub workspace: Option<String>,
    pub tool: String,
    pub input: Value,
    pub diff: Option<String>,
}

/// 审批结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApprovalDecision {
    Approved,
    Denied { feedback: Option<String> },
}

impl ApprovalDecision {
    pub fn is_approved(&self) -> bool {
        matches!(self, Self::Approved)
    }
}

/// 现有文件的三态：与 Node 一样，`missing` 与「读不了」在预览里走不同分支。
enum ExistingFile {
    Missing,
    File(TextFile),
    Unreadable,
}

fn read_existing(file: &Path) -> ExistingFile {
    match read_text_file(file, false) {
        Ok(ReadTextOutcome::Ok { file }) => ExistingFile::File(file),
        Ok(ReadTextOutcome::Failed {
            reason: TextFailure::Missing,
            ..
        }) => ExistingFile::Missing,
        _ => ExistingFile::Unreadable,
    }
}

/// `path.basename(relativePath)`。
fn basename(path: &str) -> String {
    Path::new(path)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_owned())
}

/// `std::fs::canonicalize` 在 Windows 上给 `\\?\C:\…`，Node 的 realpath 不给。
fn strip_verbatim_path(path: &Path) -> PathBuf {
    PathBuf::from(meow_tool_write::io_error::strip_verbatim(
        &path.to_string_lossy(),
    ))
}

/// `path.relative` 的组件比较：Windows 上大小写不敏感。
fn component_eq(left: &Component<'_>, right: &Component<'_>) -> bool {
    let left = left.as_os_str().to_string_lossy();
    let right = right.as_os_str().to_string_lossy();
    left.eq_ignore_ascii_case(&right)
}

fn relative_path(base: &Path, target: &Path) -> Option<String> {
    let base = strip_verbatim_path(base);
    let target = strip_verbatim_path(target);
    let base_parts: Vec<Component<'_>> = base.components().collect();
    let target_parts: Vec<Component<'_>> = target.components().collect();
    if base_parts.len() > target_parts.len() {
        return None;
    }
    if !base_parts
        .iter()
        .zip(&target_parts)
        .all(|(left, right)| component_eq(left, right))
    {
        return None;
    }
    let mut out = PathBuf::new();
    for part in &target_parts[base_parts.len()..] {
        out.push(part.as_os_str());
    }
    if out.as_os_str().is_empty() {
        return Some(".".to_owned());
    }
    Some(out.to_string_lossy().into_owned())
}

/// `displayPath(workspace, target)`：工作区内给相对路径，工作区外给绝对路径。
fn display_path(workspace: &Path, target: &Path) -> String {
    if let Some(relative) = relative_path(workspace, target) {
        return relative;
    }
    // 短路径 / junction 工作区：目标已被 realpath 展开，按真实路径重新算相对位置
    let base = std::fs::canonicalize(workspace).unwrap_or_else(|_| workspace.to_path_buf());
    let resolved = std::fs::canonicalize(target).unwrap_or_else(|_| target.to_path_buf());
    if let Some(relative) = relative_path(&base, &resolved) {
        return relative;
    }
    // 工作区外路径用绝对路径展示，避免出现大量 ..\..\
    meow_tool_write::io_error::display_path(target)
}

/// `previewWriteDiff`：before = 现有内容（不存在算空），after 按现有文件整形行尾 / BOM。
fn preview_write_diff(workspace: &Path, input: &Value) -> Option<String> {
    let target = js_string_or(input.get("path"), "");
    let content = js_string_or(input.get("content"), "");
    let file = resolve_tool_path(workspace, &target, false).ok()?;
    let existing = match read_existing(&file) {
        ExistingFile::File(file) => Some(file),
        ExistingFile::Missing => None,
        ExistingFile::Unreadable => return None,
    };
    let before = existing
        .as_ref()
        .map(|file| with_bom(&file.content, file.bom))
        .unwrap_or_default();
    let after = shape_for_write(&content, existing.as_ref());
    let label = if existing.is_some() {
        display_path(workspace, &file)
    } else {
        // 新文件只给 basename：目录还是空的，写全路径对审批没有信息量
        basename(&display_path(workspace, &file))
    };
    meow_edit::render_diff(&label, &before, &after)
}

/// `previewEditsDiff`：按顺序套用全部编辑；读不到、匹配不上、没有变化都返回 `None`。
fn preview_edits_diff(workspace: &Path, target: &str, edits: &[MultiEditItem]) -> Option<String> {
    if edits.is_empty() {
        return None;
    }
    let file = resolve_tool_path(workspace, target, false).ok()?;
    let ExistingFile::File(read) = read_existing(&file) else {
        return None;
    };
    let mut content = read.content.clone();
    for edit in edits {
        match apply_text_edit(
            &content,
            &edit.old_string,
            &edit.new_string,
            edit.replace_all,
        ) {
            EditOutcome::Ok { content: next, .. } => content = next,
            EditOutcome::Failed { .. } => return None,
        }
    }
    if content == read.content {
        return None;
    }
    meow_edit::render_diff(
        &display_path(workspace, &file),
        &with_bom(&read.content, read.bom),
        &with_bom(&content, read.bom),
    )
}

/// `previewMultiEditDiff`：每个文件一段 diff，多文件时顶部给文件数。
fn preview_multi_edit_diff(workspace: &Path, input: &Value) -> Option<String> {
    let MultiEditOutcome::Groups(groups) = read_multi_edit_groups(Some(input)) else {
        return None;
    };
    let mut sections: Vec<String> = Vec::new();
    for group in &groups {
        if let Some(diff) = preview_edits_diff(workspace, &group.path, &group.edits) {
            sections.push(diff);
        }
    }
    if sections.is_empty() {
        return None;
    }
    if sections.len() == 1 {
        return sections.pop();
    }
    Some(format!(
        "multi_edit: {} files\n\n{}",
        sections.len(),
        sections.join("\n\n")
    ))
}

/// `delete_file` 分支：读得到就给删除 diff，读不到退回 `delete <path>`。
fn preview_delete_diff(workspace: &Path, input: &Value) -> Option<String> {
    let target = js_string_or(input.get("path"), "").trim().to_owned();
    if target.is_empty() {
        return None;
    }
    let file = resolve_tool_path(workspace, &target, false).ok()?;
    match read_existing(&file) {
        ExistingFile::File(read) => meow_edit::render_diff(&target, &read.content, ""),
        _ => Some(format!("delete {target}")),
    }
}

/// `move_file` 分支：`move from → to` + 删除 diff + 新增 diff。
fn preview_move_diff(workspace: &Path, input: &Value) -> Option<String> {
    let from = js_string_or(input.get("from"), "").trim().to_owned();
    let to = js_string_or(input.get("to"), "").trim().to_owned();
    if from.is_empty() || to.is_empty() {
        return None;
    }
    let source = resolve_tool_path(workspace, &from, false).ok()?;
    let ExistingFile::File(read) = read_existing(&source) else {
        return Some(format!("move {from} → {to}"));
    };
    let header = format!("move {from} → {to}");
    let removed = meow_edit::render_diff(&from, &read.content, "").unwrap_or_default();
    let added = meow_edit::render_diff(&to, "", &read.content).unwrap_or_default();
    Some([header, removed, added].join("\n"))
}

/// `apply_patch` 分支：planPatch 的每个目标各渲染一段，`undefined` 段按空串参与 join。
fn preview_patch_diff(workspace: &Path, input: &Value) -> Option<String> {
    let patch = js_string_or(input.get("patch"), "");
    let planned = plan_patch(workspace, &patch, false).ok()?;
    let sections: Vec<String> = planned
        .iter()
        .map(|item| {
            meow_edit::render_diff(
                &item.target,
                item.before.as_deref().unwrap_or(""),
                item.after.as_deref().unwrap_or(""),
            )
            .unwrap_or_default()
        })
        .collect();
    Some(sections.join("\n"))
}

/// `previewDiff(tool, input, workspace)`：写类工具的预览 diff。
///
/// 六种写类工具一一对应 `diff.ts` 的同名分支；`allowOutsideWorkspace` 不在签名里，
/// 与 `previewDiff` 的默认值一样按工作区内解析。
pub fn preview_diff(tool: &str, input: &Value, workspace: &Path) -> Option<String> {
    match tool {
        "write_file" => preview_write_diff(workspace, input),
        "edit_file" => {
            let target = js_string_or(input.get("path"), "");
            let edits = [MultiEditItem {
                old_string: js_string_or(input.get("oldString"), ""),
                new_string: js_string_or(input.get("newString"), ""),
                replace_all: js_truthy(input.get("replaceAll")),
            }];
            preview_edits_diff(workspace, &target, &edits)
        }
        "multi_edit" => preview_multi_edit_diff(workspace, input),
        "delete_file" => preview_delete_diff(workspace, input),
        "move_file" => preview_move_diff(workspace, input),
        "apply_patch" => preview_patch_diff(workspace, input),
        _ => None,
    }
}

/// 审批放弃（拒绝 / 中止）时回灌给模型的文案。
pub fn refusal_text(feedback: Option<&str>) -> String {
    match feedback {
        Some(feedback) if !feedback.trim().is_empty() => {
            format!("Tool call not executed: the user rejected it. Reason: {feedback}")
        }
        _ => "Tool call not executed: the user rejected it.".to_owned(),
    }
}

/// 审批事件（`approval_required` / `approval_resolved`）。
pub fn approval_required_event(request: &ApprovalRequest, diff: Option<&str>) -> MeowEvent {
    crate::events::approval_required(
        &request.call_id,
        &request.session_id,
        request.workspace.as_deref(),
        &request.tool,
        request.input.clone(),
        diff,
    )
}

pub fn approval_resolved_event(
    session_id: &str,
    call_id: &str,
    decision: &ApprovalDecision,
) -> MeowEvent {
    let (approved, feedback) = match decision {
        ApprovalDecision::Approved => (true, None),
        ApprovalDecision::Denied { feedback } => (false, feedback.clone()),
    };
    MeowEvent::new(meow_events::EventPayload::ApprovalResolved(
        meow_events::ApprovalResolved {
            session_id: session_id.to_owned(),
            call_id: call_id.to_owned(),
            approved,
            by: meow_events::ApprovalBy::User,
            feedback,
        },
    ))
}
