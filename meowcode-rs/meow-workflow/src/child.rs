//! 子 Agent 结果契约与门禁判定（↔ `src/agent/child-result.ts` 的消费侧）。
//!
//! 只实现 workflow-runtime 需要的部分：门禁判定吃宿主已经校验过的 `ChildResult`
//! （`valid` / `status` / 证据字段），不负责解析报告里的 JSON 块。

use serde::Deserialize;

use crate::text::truncate_utf16;

/// 子 Agent 自报的完成状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChildStatus {
    Completed,
    Failed,
    Blocked,
}

/// juror 的终审结论（其余角色忽略）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
pub enum ChildVerdict {
    #[serde(rename = "PASS")]
    Pass,
    #[serde(rename = "FAIL")]
    Fail,
}

/// finding 的严重度。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Critical,
    Major,
    Minor,
}

#[derive(Clone, Debug, Deserialize)]
pub struct ChildFinding {
    pub severity: Severity,
    pub message: String,
    #[serde(default)]
    pub location: Option<String>,
}

/// 宿主观测到的命令执行（`argv` + 退出码）。
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChildCommand {
    pub argv: String,
    pub exit_code: i64,
}

/// 宿主观测 ground truth 已经合并进 `files_changed` / `commands`；`valid` 是 fail-closed
/// 校验结果。
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChildResult {
    pub status: ChildStatus,
    pub summary: String,
    #[serde(default)]
    pub findings: Vec<ChildFinding>,
    #[serde(default)]
    pub checked: Vec<String>,
    #[serde(default)]
    pub verdict: Option<ChildVerdict>,
    #[serde(default)]
    pub files_changed: Vec<String>,
    #[serde(default)]
    pub commands: Vec<ChildCommand>,
    #[serde(default)]
    pub block_missing: bool,
    pub valid: bool,
    #[serde(default)]
    pub invalid_reason: Option<String>,
}

/// 门禁申请结论。`none` = 不适用于当前状态，不产生迁移。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GateVerdict {
    Pass,
    Fail,
    None,
}

impl GateVerdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pass => "pass",
            Self::Fail => "fail",
            Self::None => "none",
        }
    }
}

/// `gateVerdict`：按绑定角色的证据语义判，全部吃已校验的 `ChildResult`。
/// 未知角色（架构图把门禁绑给 general / planner / scoper 等）只认 completed + valid。
pub(crate) fn gate_verdict(role: &str, result: &ChildResult) -> bool {
    if !result.valid || result.status != ChildStatus::Completed {
        return false;
    }
    match role {
        "implementer" => !result.files_changed.is_empty(),
        "reviewer" => !result
            .findings
            .iter()
            .any(|finding| finding.severity == Severity::Critical),
        // 终审 / 目标核对是 default-FAIL：critical 或 major 都算不通过。
        "juror" | "goal-checker" => !result.findings.iter().any(|finding| {
            finding.severity == Severity::Critical || finding.severity == Severity::Major
        }),
        "verifier" | "fresh-verifier" => {
            !result.commands.is_empty()
                && result.commands.iter().all(|command| command.exit_code == 0)
        }
        _ => true,
    }
}

/// `failReason`：优先 `invalidReason`（空串也算），否则 `summary.slice(0, 160)`。
pub(crate) fn fail_reason(result: &ChildResult) -> String {
    match &result.invalid_reason {
        Some(reason) => reason.clone(),
        None => truncate_utf16(&result.summary, 160),
    }
}
