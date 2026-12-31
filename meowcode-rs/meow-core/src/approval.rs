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

/// 回合层判断 `requiresApproval` 用：静态名单之外，宿主内置的 `create_plugin` 在 Node
/// 侧是 `extension-authoring` 动态工具（`requiresApproval: true`），同样必须走审批。
pub fn requires_approval_in_turn(tool: &str) -> bool {
    requires_approval(tool) || tool == "create_plugin"
}

/// 一次审批请求（`PendingApproval` 里与事件/条目相关的字段）。
#[derive(Debug, Clone, PartialEq)]
pub struct ApprovalRequest {
    pub call_id: String,
    pub session_id: String,
    pub workspace: Option<String>,
    /// 子 Agent 发起的审批指向其父会话；普通会话审批为 `None`。
    pub parent_session_id: Option<String>,
    /// 子 Agent 的 id（`task` 的子会话 id）；普通会话审批为 `None`。
    pub agent_id: Option<String>,
    /// 子 Agent 的任务描述（审批弹窗与任务卡展示来源）。
    pub agent_description: Option<String>,
    pub tool: String,
    pub input: Value,
    pub diff: Option<String>,
    /// 明显危险的命令特征（`run_command`）。
    pub risk: Option<meow_events::CommandRisk>,
    /// 审批期间目标文件被外部改动：这是第二次（最后一次）确认。
    pub stale: bool,
    /// PreToolUse / PermissionRequest hook 要求人工确认的原因。
    pub hook_reason: Option<String>,
    /// 沙箱拒绝后的「沙箱外重试」审批。
    pub sandbox_escape: Option<meow_events::SandboxEscape>,
}

/// 用户批准时勾选的「本项目不再询问」范围（↔ `ApprovalRememberScope`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalRemember {
    Tool,
    Path,
    CommandExact,
    CommandPrefix,
}

impl ApprovalRemember {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "tool" => Some(Self::Tool),
            "path" => Some(Self::Path),
            "command-exact" => Some(Self::CommandExact),
            "command-prefix" => Some(Self::CommandPrefix),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tool => "tool",
            Self::Path => "path",
            Self::CommandExact => "command-exact",
            Self::CommandPrefix => "command-prefix",
        }
    }
}

/// 审批结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApprovalDecision {
    Approved,
    /// 批准并记住（本项目不再询问）。
    ApprovedWithRemember {
        remember: ApprovalRemember,
    },
    Denied {
        feedback: Option<String>,
    },
}

impl ApprovalDecision {
    pub fn is_approved(&self) -> bool {
        matches!(self, Self::Approved | Self::ApprovedWithRemember { .. })
    }

    pub fn remember_scope(&self) -> Option<ApprovalRemember> {
        match self {
            Self::ApprovedWithRemember { remember } => Some(*remember),
            _ => None,
        }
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

/// 拒绝文案的行为引导（`runtime.ts:949` 的 `DENIAL_GUIDANCE`）。
pub const DENIAL_GUIDANCE: &str = " Do not retry this call unchanged or bypass a denial with another tool; if independent work remains, continue it.";

/// 审批拒绝时回灌给模型的文案（`runtime.ts:953` 的 `denialOutput`）。
pub fn denial_output(decision: &ApprovalDecision) -> String {
    match decision {
        ApprovalDecision::Denied {
            feedback: Some(feedback),
        } if !feedback.is_empty() => {
            format!("User denied this tool call. Reason: {feedback}{DENIAL_GUIDANCE}")
        }
        _ => format!("User denied this tool call.{DENIAL_GUIDANCE}"),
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

/// `meow-approval` 的命令风险 → 线上事件的 `CommandRisk`（两套枚举同形）。
pub fn event_risk(risk: &meow_approval::CommandRisk) -> meow_events::CommandRisk {
    use meow_approval::CommandRiskCategory as SourceCategory;
    use meow_events::{CommandRiskCategory as TargetCategory, CommandRiskLevel};
    let categories = risk
        .categories
        .iter()
        .map(|category| match category {
            SourceCategory::DiskSystem => TargetCategory::DiskSystem,
            SourceCategory::RecursiveDelete => TargetCategory::RecursiveDelete,
            SourceCategory::CredentialAccess => TargetCategory::CredentialAccess,
            SourceCategory::EnvDump => TargetCategory::EnvDump,
            SourceCategory::RemoteExec => TargetCategory::RemoteExec,
            SourceCategory::InlineExec => TargetCategory::InlineExec,
            SourceCategory::SystemConfig => TargetCategory::SystemConfig,
            SourceCategory::PrivilegeEscalation => TargetCategory::PrivilegeEscalation,
            SourceCategory::ProcessKill => TargetCategory::ProcessKill,
            SourceCategory::DestructiveGit => TargetCategory::DestructiveGit,
            SourceCategory::PublishDeploy => TargetCategory::PublishDeploy,
        })
        .collect();
    meow_events::CommandRisk {
        level: match risk.level {
            meow_approval::CommandRiskLevel::High => CommandRiskLevel::High,
            meow_approval::CommandRiskLevel::Medium => CommandRiskLevel::Medium,
        },
        categories,
        reasons: risk.reasons.clone(),
    }
}

/// 带 `risk` 字段的 `approval_required`（`run_command` 的高危特征提示）。
pub fn approval_required_event_with_risk(
    request: &ApprovalRequest,
    diff: Option<&str>,
    risk: Option<&meow_approval::CommandRisk>,
) -> MeowEvent {
    let mut event = approval_required_event(request, diff);
    if let meow_events::EventPayload::ApprovalRequired(payload) = &mut event.payload {
        payload.risk = risk.map(event_risk);
    }
    event
}

pub fn approval_resolved_event(
    session_id: &str,
    call_id: &str,
    decision: &ApprovalDecision,
) -> MeowEvent {
    approval_resolved_event_by(session_id, call_id, decision, meow_events::ApprovalBy::User)
}

/// 指定结算人的 `approval_resolved`（`by: "hook"` 用于 PermissionRequest 自动应答）。
pub fn approval_resolved_event_by(
    session_id: &str,
    call_id: &str,
    decision: &ApprovalDecision,
    by: meow_events::ApprovalBy,
) -> MeowEvent {
    let approved = decision.is_approved();
    let feedback = match decision {
        ApprovalDecision::Denied { feedback } => feedback.clone(),
        _ => None,
    };
    MeowEvent::new(meow_events::EventPayload::ApprovalResolved(
        meow_events::ApprovalResolved {
            session_id: session_id.to_owned(),
            call_id: call_id.to_owned(),
            approved,
            by,
            feedback,
        },
    ))
}

// ---------------------------------------------------------------------------
// 项目级审批规则与「auto / full / 规则」自动批准（`runtime.ts:501-680`、`:1615-1681`）
// ---------------------------------------------------------------------------

/// `WRITABLE_ROOT_TOOLS`（`runtime.ts:501`）：目标路径可校验的写类工具。
pub const WRITABLE_ROOT_TOOLS: [&str; 6] = [
    "write_file",
    "edit_file",
    "multi_edit",
    "delete_file",
    "move_file",
    "apply_patch",
];

pub fn is_writable_root_tool(tool: &str) -> bool {
    WRITABLE_ROOT_TOOLS.contains(&tool)
}

/// `writablePaths`（`runtime.ts:555`）：这次调用要动的全部路径。
pub fn writable_paths(tool: &str, input: &Value) -> Vec<String> {
    let empty = serde_json::Map::new();
    let args = input.as_object().unwrap_or(&empty);
    if tool == "multi_edit" {
        let paths = meow_patch::multi_edit_paths(Some(input));
        if !paths.is_empty() {
            return paths;
        }
    }
    if tool == "move_file" {
        let from = args
            .get("from")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let to = args.get("to").and_then(Value::as_str).unwrap_or("").trim();
        return [from, to]
            .into_iter()
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .collect();
    }
    if tool == "apply_patch" {
        return meow_patch::patch_paths(args.get("patch").and_then(Value::as_str).unwrap_or(""));
    }
    let target = args
        .get("path")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if target.is_empty() {
        Vec::new()
    } else {
        vec![target.to_owned()]
    }
}

/// `writableRootViolation`：返回第一个越界路径；全部在区内返回 `None`；
/// 参数里没有路径返回 `Some("")`（Node 的 `""` 不是 `null`，`writableTarget` 仍为假）。
pub fn writable_root_violation(workspace: &Path, tool: &str, input: &Value) -> Option<String> {
    let paths = writable_paths(tool, input);
    if paths.is_empty() {
        return Some(String::new());
    }
    paths.into_iter().find(|target| {
        meow_tool_read::paths::resolve_tool_path(workspace, target, false, &[]).is_err()
    })
}

/// `approvalTargetFiles`（`runtime.ts:1598`）：写类工具在审批时需要盯住的绝对路径。
pub fn approval_target_files(
    workspace: &Path,
    tool: &str,
    input: &Value,
    allow_outside: bool,
) -> Vec<String> {
    let mut files = Vec::new();
    for target in writable_paths(tool, input) {
        if let Ok(file) =
            meow_tool_read::paths::resolve_tool_path(workspace, &target, allow_outside, &[])
        {
            files.push(file.to_string_lossy().into_owned());
        }
    }
    files
}

/// `captureVersion`：文件当前版本的稳定标识；不存在时 `"absent"`。
pub fn capture_versions(files: &[String]) -> Vec<String> {
    files
        .iter()
        .map(|file| meow_tool_read::read_state::file_version(Path::new(file)))
        .collect()
}

fn current_platform() -> meow_approval::Platform {
    #[cfg(windows)]
    {
        meow_approval::Platform::Win32
    }
    #[cfg(not(windows))]
    {
        meow_approval::Platform::Posix
    }
}

fn approvals_file(workspace: &Path) -> PathBuf {
    workspace.join(".meowcode").join("approvals.json")
}

/// `readApprovalRules`：文件缺失 / 坏 JSON / `rules` 不是数组都退化成空表。
pub fn read_approval_rules(workspace: &Path) -> Vec<meow_approval::ApprovalRule> {
    let Ok(text) = std::fs::read_to_string(approvals_file(workspace)) else {
        return Vec::new();
    };
    let Ok(parsed) = serde_json::from_str::<Value>(&text) else {
        return Vec::new();
    };
    let Some(items) = parsed.get("rules").and_then(Value::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .filter(|rule| {
            rule.get("id").and_then(Value::as_str).is_some()
                && rule.get("tool").and_then(Value::as_str).is_some()
                && rule
                    .pointer("/match/kind")
                    .and_then(Value::as_str)
                    .is_some()
                && rule
                    .pointer("/match/value")
                    .and_then(Value::as_str)
                    .is_some()
                && rule.get("createdAt").and_then(Value::as_str).is_some()
        })
        .filter_map(|rule| serde_json::from_value(rule.clone()).ok())
        .collect()
}

/// `addApprovalRule`：同 `tool + kind + value` 的规则只保留最新一条，落盘格式与 Node 一致。
pub fn add_approval_rule(
    workspace: &Path,
    tool: &str,
    kind: &str,
    value: &str,
    file_sha: Option<&str>,
) -> Result<meow_approval::ApprovalRule, String> {
    use meow_session::{Clock, IdSource, RandomIds, SystemClock};
    let mut rules = read_approval_rules(workspace);
    rules.retain(|rule| {
        !(rule.tool == tool && rule.r#match.kind == kind && rule.r#match.value == value)
    });
    let mut ids = RandomIds::default();
    let rule = meow_approval::ApprovalRule {
        id: ids.next_uuid(),
        tool: tool.to_owned(),
        r#match: meow_approval::ApprovalRuleMatch {
            kind: kind.to_owned(),
            value: value.to_owned(),
            file_sha: file_sha
                .filter(|sha| !sha.is_empty())
                .map(|sha| Value::String(sha.to_owned())),
        },
        created_at: SystemClock.now_iso(),
    };
    rules.push(rule.clone());
    let start = rules.len().saturating_sub(200);
    let payload = serde_json::json!({
        "version": 1,
        "rules": &rules[start..],
    });
    let text = serde_json::to_string_pretty(&payload).map_err(|error| error.to_string())?;
    let file = approvals_file(workspace);
    if let Some(parent) = file.parent() {
        std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    meow_session::atomic::write_text_atomic(&file, &format!("{text}\n"), &mut ids)
        .map_err(|error| error.to_string())?;
    Ok(rule)
}

fn js_string_field(input: &Value, key: &str) -> String {
    match input.get(key) {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Number(number)) => number.to_string(),
        Some(Value::Bool(flag)) => flag.to_string(),
        _ => String::new(),
    }
}

/// `tryRememberedApproval`：命中项目级规则则跳过弹窗；高危命令与变化后的文件不算命中。
pub fn try_remembered_rule(
    workspace: &Path,
    tool: &str,
    input: &Value,
    risk: Option<&meow_approval::CommandRisk>,
    allow_outside: bool,
) -> Option<meow_approval::ApprovalRule> {
    if risk.is_some_and(|risk| risk.level == meow_approval::CommandRiskLevel::High) {
        return None;
    }
    let rules = read_approval_rules(workspace);
    if rules.is_empty() {
        return None;
    }
    if tool == "run_command" {
        let command = js_string_field(input, "command");
        let match_input = meow_approval::ApprovalRuleMatchInput {
            tool: tool.to_owned(),
            command: Some(command),
            targets: None,
        };
        return meow_approval::match_approval_rule(&rules, &match_input).cloned();
    }
    if is_writable_root_tool(tool) {
        let files = approval_target_files(workspace, tool, input, allow_outside);
        let workspace_text = workspace.to_string_lossy();
        let platform = current_platform();
        let targets = files
            .iter()
            .map(|file| meow_approval::ApprovalTarget {
                path: meow_approval::to_rule_path(&workspace_text, file, platform),
                version: meow_tool_read::read_state::file_version(Path::new(file)),
            })
            .collect::<Vec<_>>();
        let match_input = meow_approval::ApprovalRuleMatchInput {
            tool: tool.to_owned(),
            command: None,
            targets: Some(targets),
        };
        return meow_approval::match_approval_rule(&rules, &match_input).cloned();
    }
    let match_input = meow_approval::ApprovalRuleMatchInput {
        tool: tool.to_owned(),
        command: None,
        targets: None,
    };
    meow_approval::match_approval_rule(&rules, &match_input).cloned()
}

/// `rememberApproval`：用户批准时勾选「本项目不再询问」，按工具类型落一条规则。
pub fn remember_approval(
    workspace: &Path,
    tool: &str,
    input: &Value,
    scope: ApprovalRemember,
    targets: &[String],
    versions: &[String],
) -> Option<String> {
    if is_writable_root_tool(tool) {
        if scope != ApprovalRemember::Path || targets.is_empty() {
            return None;
        }
        let workspace_text = workspace.to_string_lossy();
        let platform = current_platform();
        let mut last_id = None;
        for (index, target) in targets.iter().enumerate() {
            let value = meow_approval::to_rule_path(&workspace_text, target, platform);
            let version = versions.get(index).map(String::as_str);
            if let Ok(rule) = add_approval_rule(workspace, tool, "path", &value, version) {
                last_id = Some(rule.id);
            }
        }
        return last_id;
    }
    if tool == "run_command" {
        let raw_command = js_string_field(input, "command");
        let command = meow_store::js::trim_js(&raw_command).to_owned();
        if command.is_empty() {
            return None;
        }
        if scope == ApprovalRemember::CommandPrefix {
            let prefix = meow_approval::command_prefix(&command)?;
            return add_approval_rule(workspace, tool, "command-prefix", &prefix, None)
                .ok()
                .map(|rule| rule.id);
        }
        return add_approval_rule(workspace, tool, "command-exact", &command, None)
            .ok()
            .map(|rule| rule.id);
    }
    if scope != ApprovalRemember::Tool {
        return None;
    }
    add_approval_rule(workspace, tool, "tool", tool, None)
        .ok()
        .map(|rule| rule.id)
}

/// `loadCommandPolicy`：`.meowcode/policy.json`；读不到或解析失败按空策略。
pub fn load_command_policy(workspace: &Path) -> Option<meow_approval::CommandPolicy> {
    let raw = std::fs::read_to_string(workspace.join(".meowcode").join("policy.json")).ok()?;
    meow_approval::parse_command_policy(&raw).ok()
}

/// `autoApprovalReason`（`runtime.ts:534`）：auto 模式下能否自动放行以及留痕原因。
pub fn auto_approval_reason(
    tool: &str,
    writable_target: bool,
    risk: Option<&meow_approval::CommandRisk>,
) -> Option<&'static str> {
    if tool == "run_command" {
        return match risk {
            None => Some("low_risk_command"),
            Some(risk) if risk.categories.is_empty() => Some("low_risk_command"),
            Some(_) => None,
        };
    }
    writable_target.then_some("writable_root")
}

#[cfg(test)]
mod policy_tests {
    use super::*;
    use serde_json::json;

    fn temp_workspace(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("meow-core-approval-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create workspace");
        dir
    }

    #[test]
    fn remember_scope_parses_only_the_four_known_values() {
        assert_eq!(
            ApprovalRemember::parse("tool"),
            Some(ApprovalRemember::Tool)
        );
        assert_eq!(
            ApprovalRemember::parse("path"),
            Some(ApprovalRemember::Path)
        );
        assert_eq!(
            ApprovalRemember::parse("command-exact"),
            Some(ApprovalRemember::CommandExact)
        );
        assert_eq!(
            ApprovalRemember::parse("command-prefix"),
            Some(ApprovalRemember::CommandPrefix)
        );
        assert_eq!(ApprovalRemember::parse("everything"), None);
        let approved = ApprovalDecision::ApprovedWithRemember {
            remember: ApprovalRemember::Path,
        };
        assert!(approved.is_approved());
        assert_eq!(approved.remember_scope(), Some(ApprovalRemember::Path));
        assert_eq!(ApprovalDecision::Approved.remember_scope(), None);
    }

    #[test]
    fn writable_root_violation_checks_every_target() {
        let workspace = temp_workspace("violation");
        assert_eq!(
            writable_root_violation(&workspace, "write_file", &json!({"path": "a.txt"})),
            None
        );
        let outside = std::env::temp_dir().join("meow-outside-root.txt");
        assert_eq!(
            writable_root_violation(
                &workspace,
                "write_file",
                &json!({"path": outside.to_string_lossy()})
            ),
            Some(outside.to_string_lossy().into_owned())
        );
        assert_eq!(
            writable_root_violation(&workspace, "write_file", &json!({})),
            Some(String::new())
        );
        let _ = std::fs::remove_dir_all(&workspace);
    }

    #[test]
    fn path_rule_with_file_sha_expires_when_the_file_changes() {
        let workspace = meow_tool_read::paths::canonical_path_sync(&temp_workspace("path-rule"));
        let file = workspace.join("a.txt");
        std::fs::write(&file, "one").expect("write file");
        let input = json!({"path": "a.txt", "content": "two"});
        let targets = approval_target_files(&workspace, "write_file", &input, false);
        assert_eq!(targets.len(), 1);
        let versions = capture_versions(&targets);
        let rule_id = remember_approval(
            &workspace,
            "write_file",
            &input,
            ApprovalRemember::Path,
            &targets,
            &versions,
        )
        .expect("rule persisted");
        assert!(!rule_id.is_empty());

        let rules = read_approval_rules(&workspace);
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].r#match.kind, "path");
        assert_eq!(rules[0].r#match.value, "a.txt");
        assert!(rules[0].r#match.file_sha.is_some());
        assert!(try_remembered_rule(&workspace, "write_file", &input, None, false).is_some());

        // 文件版本变化后规则自动失效。
        std::fs::write(&file, "changed externally").expect("mutate file");
        assert!(try_remembered_rule(&workspace, "write_file", &input, None, false).is_none());
        let _ = std::fs::remove_dir_all(&workspace);
    }

    #[test]
    fn command_and_tool_rules_match_prefix_exact_and_high_risk_guard() {
        let workspace = temp_workspace("command-rules");
        let command_input = json!({"command": "pnpm run test:unit"});
        let rule_id = remember_approval(
            &workspace,
            "run_command",
            &command_input,
            ApprovalRemember::CommandPrefix,
            &[],
            &[],
        )
        .expect("prefix rule");
        assert!(!rule_id.is_empty());
        assert_eq!(
            read_approval_rules(&workspace)[0].r#match.value,
            "pnpm run test:unit"
        );
        assert!(
            try_remembered_rule(
                &workspace,
                "run_command",
                &json!({"command": "pnpm run test:unit --watch"}),
                None,
                false
            )
            .is_some()
        );
        assert!(
            try_remembered_rule(
                &workspace,
                "run_command",
                &json!({"command": "pnpm run build"}),
                None,
                false
            )
            .is_none()
        );
        // 高危命令即使命中规则也不放行。
        let high = meow_approval::assess_command_risk("rm -rf /");
        assert!(
            high.as_ref()
                .is_some_and(|risk| risk.level == meow_approval::CommandRiskLevel::High)
        );
        assert!(
            try_remembered_rule(
                &workspace,
                "run_command",
                &json!({"command": "pnpm run test"}),
                high.as_ref(),
                false
            )
            .is_none()
        );

        // 普通工具（含动态工具）走 tool 级规则；重复写入只保留最新一条。
        assert!(
            remember_approval(
                &workspace,
                "mcp__demo__run",
                &json!({}),
                ApprovalRemember::Tool,
                &[],
                &[],
            )
            .is_some()
        );
        assert!(
            remember_approval(
                &workspace,
                "mcp__demo__run",
                &json!({}),
                ApprovalRemember::Tool,
                &[],
                &[],
            )
            .is_some()
        );
        assert_eq!(read_approval_rules(&workspace).len(), 2);
        assert!(
            try_remembered_rule(&workspace, "mcp__demo__run", &json!({}), None, false).is_some()
        );
        let _ = std::fs::remove_dir_all(&workspace);
    }

    #[test]
    fn auto_reason_only_allows_writable_roots_and_low_risk_commands() {
        assert_eq!(
            auto_approval_reason("write_file", true, None),
            Some("writable_root")
        );
        assert_eq!(auto_approval_reason("write_file", false, None), None);
        assert_eq!(
            auto_approval_reason("run_command", false, None),
            Some("low_risk_command")
        );
        let risky = meow_approval::assess_command_risk("rm -rf ..");
        assert!(risky.is_some());
        assert_eq!(
            auto_approval_reason("run_command", false, risky.as_ref()),
            None
        );
    }

    #[test]
    fn create_plugin_is_part_of_the_turn_approval_gate() {
        assert!(requires_approval_in_turn("write_file"));
        assert!(requires_approval_in_turn("create_plugin"));
        assert!(!requires_approval_in_turn("create_skill"));
        assert!(!requires_approval_in_turn("read_file"));
    }
}
