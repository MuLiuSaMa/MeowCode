//! 计划清单新鲜度（todolist 维护）的纯逻辑。
//!
//! 对齐 Node 基线的 `src/agent/plan-freshness.ts` + runtime hooks，并做两处改良：
//! - 没有清单时的「建清单」提醒门槛从 1 个加权改动提高到 [`PLAN_NUDGE_STEP`]
//!   （单文件小修不打扰，参考 Codex/Claude 的「3+ 步才建清单」原则）；
//! - 注入的提醒附带当前清单快照（Claude Code / ZCode 的做法），模型不必回翻历史。

use std::sync::OnceLock;

use meow_events::{PlanStep, PlanStepStatus};
use meow_patch::{MultiEditOutcome, read_multi_edit_groups};
use meow_session::json::JsValue;
use regex::Regex;
use serde_json::Value;

/// 轮间提醒的触发间隔（按**加权变更数**计）。
///
/// Node 原版是 2（当时建清单提醒用 1、更新提醒用 2）；这里统一为 2：单文件小修
/// 不至于被催着建清单。
pub const PLAN_NUDGE_STEP: u32 = 2;

/// 计划快照注记的前缀（压缩/裁剪后回填上下文用，Node 同款）。
pub const PLAN_CONTEXT_PREFIX: &str = "Runtime context: current task plan";

/// 有清单、还有未完成步骤，且连续改动没同步清单时的轮间提醒。
pub const UPDATE_NUDGE: &str = "[plan] You have made several file changes since the checklist was last updated. Call update_plan now: mark finished steps completed, mark the step you are working on in_progress, and keep titles current. Do not batch several finished steps into a later update.";

/// 没有清单但已经开始改文件时的轻提醒（每回合最多一次；plan 模式不发）。
pub const CREATE_NUDGE: &str = "[plan] No checklist exists yet and this turn already changed files. Call update_plan once to list the remaining steps (finished work can be one completed entry); skip it if you are about to finish.";

/// 收尾同步闸：清单还有未完成步骤、本回合又改过文件时拦一次。
pub const FINISH_GATE: &str = "[plan] The turn is ending with unfinished checklist steps after recent file changes. Call update_plan once: mark the steps you actually finished as completed and keep only genuinely unfinished steps open.";

/// 新回合归档全绿清单时的注记（Node 同款）。
pub const RETIRE_NOTE: &str = "[plan] The previous checklist is fully completed and archived. If this request needs a checklist, call update_plan with a fresh list; do not carry over completed steps from the previous checklist.";

/// 参与「改动量」统计的工具。读取/搜索不算——它们不改变工作区。
const PLAN_MUTATION_TOOLS: &[&str] = &[
    "write_file",
    "edit_file",
    "multi_edit",
    "apply_patch",
    "delete_file",
    "move_file",
];

/// `apply_patch` 的文件头：`*** Update File: path` / `*** Add File:` / `*** Delete File:`。
fn patch_header_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?m)^\*\*\*\s+(?:Update|Add|Delete)\s+File:\s*\S+")
            .expect("patch header regex is valid")
    })
}

fn patch_file_count(patch: Option<&Value>) -> u32 {
    let Some(text) = patch
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
    else {
        return 0;
    };
    patch_header_regex().find_iter(text).count() as u32
}

/// 一次写类调用折算成多少个「改动单位」。
///
/// - `multi_edit`：按分组数（= 不同文件数）算，同一文件改十行仍是一处改动；
/// - `apply_patch`：按 patch 里的文件头数算；
/// - 其余：1；解析失败一律记 1（宁可少算，也别因参数格式丢掉计数）。
pub fn mutation_weight(tool: &str, input: Option<&Value>) -> u32 {
    if !PLAN_MUTATION_TOOLS.contains(&tool) {
        return 0;
    }
    match tool {
        "multi_edit" => match read_multi_edit_groups(input) {
            MultiEditOutcome::Groups(groups) => (groups.len() as u32).max(1),
            MultiEditOutcome::Error(_) => 1,
        },
        "apply_patch" => patch_file_count(input.and_then(|value| value.get("patch"))).max(1),
        _ => 1,
    }
}

pub fn has_open_steps(steps: &[PlanStep]) -> bool {
    steps.iter().any(|step| {
        !matches!(
            step.status,
            PlanStepStatus::Completed | PlanStepStatus::Cancelled
        )
    })
}

pub fn all_finished(steps: &[PlanStep]) -> bool {
    !steps.is_empty()
        && steps.iter().all(|step| {
            matches!(
                step.status,
                PlanStepStatus::Completed | PlanStepStatus::Cancelled
            )
        })
}

pub fn status_text(status: &PlanStepStatus) -> &'static str {
    match status {
        PlanStepStatus::Pending => "pending",
        PlanStepStatus::InProgress => "in_progress",
        PlanStepStatus::Completed => "completed",
        PlanStepStatus::Cancelled => "cancelled",
    }
}

/// `renderPlan`（`runtime.ts:272`）：`1. [status] title` 逐行。
pub fn render_steps(steps: &[PlanStep]) -> String {
    steps
        .iter()
        .enumerate()
        .map(|(index, step)| {
            format!(
                "{}. [{}] {}",
                index + 1,
                status_text(&step.status),
                step.title
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// 压缩/裁剪后回填的「当前计划」快照注记。
pub fn plan_context_note(steps: &[PlanStep]) -> String {
    format!(
        "{PLAN_CONTEXT_PREFIX} (latest snapshot; supersedes earlier plans):\n{}",
        render_steps(steps)
    )
}

/// 会话里最后一条 `plan` 条目的步骤；没有 plan 条目返回 `None`（空清单返回 `Some(vec![])`）。
pub fn latest_plan_steps(entries: &[JsValue]) -> Option<Vec<PlanStep>> {
    for entry in entries.iter().rev() {
        let Some(text) = entry.stringify() else {
            continue;
        };
        let Ok(value) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        if value.get("type").and_then(Value::as_str) != Some("plan") {
            continue;
        }
        let steps = value
            .get("steps")
            .and_then(Value::as_array)
            .map(|steps| {
                steps
                    .iter()
                    .filter_map(|step| serde_json::from_value::<PlanStep>(step.clone()).ok())
                    .collect()
            })
            .unwrap_or_default();
        return Some(steps);
    }
    None
}

/// 会话里最后一条「当前计划」快照注记（source=plan 且以前缀开头）。
pub fn latest_stored_plan_note(entries: &[JsValue]) -> Option<String> {
    for entry in entries.iter().rev() {
        let Some(text) = entry.stringify() else {
            continue;
        };
        let Ok(value) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        if value.get("type").and_then(Value::as_str) != Some("context_note") {
            continue;
        }
        if value.get("source").and_then(Value::as_str) != Some("plan") {
            continue;
        }
        let Some(content) = value.get("content").and_then(Value::as_str) else {
            continue;
        };
        if content.starts_with(PLAN_CONTEXT_PREFIX) {
            return Some(content.to_owned());
        }
    }
    None
}

/// 提醒种类：更新已有清单 / 建一份新清单。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NudgeKind {
    Update,
    Create,
}

/// 计划新鲜度的回合内计数（Node `createLoopHooks` 的几个 runtime 字段）。
#[derive(Debug, Default)]
pub struct PlanFreshness {
    /// 自上次成功 update_plan 以来累计的加权变更数
    pub mutations: u32,
    /// 上次提醒时的 mutations 值；0 = 本回合还没提醒过
    pub nudged_at: u32,
    /// 本回合是否已经推过「建清单」——只推一次，避免每轮啰嗦
    pub no_plan_nudged: bool,
    /// 本回合是否有过写操作。与 mutations 分开记：收尾闸判的是「这回合改过文件没有」，
    /// 不能被 update_plan 自己清零。
    pub turn_had_mutations: bool,
}

impl PlanFreshness {
    pub fn record_tool(&mut self, name: &str, input: Option<&Value>) {
        let weight = mutation_weight(name, input);
        if weight > 0 {
            self.mutations = self.mutations.saturating_add(weight);
            self.turn_had_mutations = true;
        }
    }

    pub fn record_plan_update(&mut self) {
        self.mutations = 0;
        self.nudged_at = 0;
    }

    /// 轮间提醒决策。
    ///
    /// - 没有清单：累计到 [`PLAN_NUDGE_STEP`] 且本回合没推过、且允许建（非 plan 模式）
    ///   → 推一次「建清单」；
    /// - 有清单且还有未完成步骤：每再累计 [`PLAN_NUDGE_STEP`] 个改动单位提醒一次；
    /// - 清单全部完成：不提醒。
    pub fn decide_nudge(
        &mut self,
        has_plan: bool,
        has_open_steps: bool,
        allow_create: bool,
    ) -> Option<NudgeKind> {
        if !has_plan {
            if self.no_plan_nudged || !allow_create || self.mutations < PLAN_NUDGE_STEP {
                return None;
            }
            self.no_plan_nudged = true;
            return Some(NudgeKind::Create);
        }
        if !has_open_steps {
            return None;
        }
        if self.mutations.saturating_sub(self.nudged_at) < PLAN_NUDGE_STEP {
            return None;
        }
        self.nudged_at = self.mutations;
        Some(NudgeKind::Update)
    }

    /// 收尾同步闸：清单还有未完成步骤，且本回合改过文件。
    pub fn block_turn_end(&self, has_open_steps: bool) -> bool {
        has_open_steps && self.turn_had_mutations
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn steps(value: Value) -> Vec<PlanStep> {
        serde_json::from_value(value).expect("steps fixture")
    }

    #[test]
    fn mutation_weights_follow_the_node_rules() {
        for tool in ["write_file", "edit_file", "delete_file", "move_file"] {
            assert_eq!(
                mutation_weight(tool, Some(&json!({"path": "a"}))),
                1,
                "{tool}"
            );
        }
        assert_eq!(mutation_weight("read_file", Some(&json!({"path": "a"}))), 0);
        assert_eq!(mutation_weight("run_code", None), 0);
        // multi_edit 按不同路径分组数；参数非法记 1
        assert_eq!(
            mutation_weight(
                "multi_edit",
                Some(&json!({"edits": [
                    {"path": "a", "oldString": "1", "newString": "2"},
                    {"path": "b", "oldString": "1", "newString": "2"},
                    {"path": "a", "oldString": "3", "newString": "4"}
                ]}))
            ),
            2
        );
        assert_eq!(mutation_weight("multi_edit", Some(&json!({}))), 1);
        // apply_patch 按文件头行数；没有头也记 1（宁可少算）
        assert_eq!(
            mutation_weight(
                "apply_patch",
                Some(
                    &json!({"patch": "*** Begin Patch\n*** Update File: a.txt\n*** Add File: b.txt\n*** Delete File: c.txt\n*** End Patch"})
                )
            ),
            3
        );
        assert_eq!(
            mutation_weight("apply_patch", Some(&json!({"patch": "x"}))),
            1
        );
        assert_eq!(
            mutation_weight("apply_patch", Some(&json!({"patch": 7}))),
            1
        );
    }

    #[test]
    fn open_and_finished_steps() {
        let open = steps(json!([
            {"title": "a", "status": "completed"},
            {"title": "b", "status": "pending"}
        ]));
        assert!(has_open_steps(&open));
        assert!(!all_finished(&open));
        let done = steps(json!([
            {"title": "a", "status": "completed"},
            {"title": "b", "status": "cancelled"}
        ]));
        assert!(!has_open_steps(&done));
        assert!(all_finished(&done));
        assert!(!all_finished(&[]));
    }

    #[test]
    fn create_nudge_needs_two_weighted_changes_and_fires_once() {
        let mut plan = PlanFreshness::default();
        assert_eq!(plan.decide_nudge(false, false, true), None);
        plan.record_tool("write_file", Some(&json!({"path": "a"})));
        assert_eq!(
            plan.decide_nudge(false, false, true),
            None,
            "1 处改动不打扰"
        );
        plan.record_tool(
            "multi_edit",
            Some(&json!({"edits": [
                {"path": "b", "oldString": "1", "newString": "2"},
                {"path": "c", "oldString": "1", "newString": "2"}
            ]})),
        );
        assert_eq!(
            plan.decide_nudge(false, false, true),
            Some(NudgeKind::Create)
        );
        plan.record_tool("write_file", Some(&json!({"path": "d"})));
        assert_eq!(
            plan.decide_nudge(false, false, true),
            None,
            "每回合只推一次"
        );
    }

    #[test]
    fn create_nudge_is_skipped_in_plan_mode() {
        let mut plan = PlanFreshness::default();
        plan.record_tool("write_file", Some(&json!({"path": "a"})));
        plan.record_tool("write_file", Some(&json!({"path": "b"})));
        assert_eq!(plan.decide_nudge(false, false, false), None);
        assert!(!plan.no_plan_nudged, "被模式跳过不消耗一次性提醒");
    }

    #[test]
    fn update_nudge_fires_every_two_mutations_and_resets_on_plan_update() {
        let mut plan = PlanFreshness::default();
        plan.record_tool("write_file", Some(&json!({"path": "a"})));
        assert_eq!(plan.decide_nudge(true, true, true), None);
        plan.record_tool("write_file", Some(&json!({"path": "b"})));
        assert_eq!(plan.decide_nudge(true, true, true), Some(NudgeKind::Update));
        // 没有新改动 → 不重复提醒
        assert_eq!(plan.decide_nudge(true, true, true), None);
        plan.record_tool("write_file", Some(&json!({"path": "c"})));
        assert_eq!(plan.decide_nudge(true, true, true), None);
        plan.record_tool("write_file", Some(&json!({"path": "d"})));
        assert_eq!(plan.decide_nudge(true, true, true), Some(NudgeKind::Update));
        plan.record_plan_update();
        assert_eq!(plan.mutations, 0);
        assert_eq!(plan.nudged_at, 0);
        assert!(plan.turn_had_mutations, "update_plan 不清收尾闸判据");
        // 清单全部完成 → 不再提醒
        plan.record_tool("write_file", Some(&json!({"path": "e"})));
        plan.record_tool("write_file", Some(&json!({"path": "f"})));
        assert_eq!(plan.decide_nudge(true, false, true), None);
    }

    #[test]
    fn finish_gate_needs_open_steps_and_mutations_this_turn() {
        let mut plan = PlanFreshness::default();
        assert!(!plan.block_turn_end(true), "没改过文件不拦");
        plan.record_tool("write_file", Some(&json!({"path": "a"})));
        assert!(plan.block_turn_end(true));
        assert!(!plan.block_turn_end(false), "全完成不拦");
        plan.record_plan_update();
        assert!(plan.block_turn_end(true), "清计数后本回合仍算改过文件");
    }

    #[test]
    fn notes_render_the_node_snapshot_shape() {
        let steps = steps(json!([
            {"title": "第一步", "status": "in_progress"},
            {"title": "第二步", "status": "pending"}
        ]));
        assert_eq!(
            render_steps(&steps),
            "1. [in_progress] 第一步\n2. [pending] 第二步"
        );
        assert_eq!(
            plan_context_note(&steps),
            "Runtime context: current task plan (latest snapshot; supersedes earlier plans):\n1. [in_progress] 第一步\n2. [pending] 第二步"
        );
    }

    #[test]
    fn latest_plan_reads_the_last_plan_entry() {
        let entries = [
            JsValue::parse(r#"{"type":"plan","steps":[{"title":"a","status":"completed"}]}"#)
                .unwrap(),
            JsValue::parse(r#"{"type":"message","message":{"role":"user","content":"hi"}}"#)
                .unwrap(),
            JsValue::parse(r#"{"type":"plan","steps":[]}"#).unwrap(),
        ];
        let plan = latest_plan_steps(&entries).expect("plan entry");
        assert!(plan.is_empty(), "最后一条是空 plan");
        assert_eq!(latest_plan_steps(&entries[..2]).unwrap()[0].title, "a");
        assert_eq!(latest_plan_steps(&entries[..1]).unwrap()[0].title, "a");
        assert!(
            latest_plan_steps(
                &entries[..2][..1]
                    .iter()
                    .take(0)
                    .cloned()
                    .collect::<Vec<_>>()
            )
            .is_none()
        );
    }

    #[test]
    fn stored_plan_note_only_matches_the_context_prefix() {
        let entries = [
            JsValue::parse(
                r#"{"type":"context_note","source":"plan","content":"[plan] other"}"#,
            )
            .unwrap(),
            JsValue::parse(
                r#"{"type":"context_note","source":"plan","content":"Runtime context: current task plan (latest snapshot):\n1. [pending] a"}"#,
            )
            .unwrap(),
        ];
        assert_eq!(
            latest_stored_plan_note(&entries).as_deref(),
            Some("Runtime context: current task plan (latest snapshot):\n1. [pending] a")
        );
    }
}
