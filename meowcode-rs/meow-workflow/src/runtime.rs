//! 治理运行时：tier 准入、lane 依赖推进、门禁落账、失败回跳/阻塞与前沿提示。
//!
//! 逐字对齐 `src/agent/workflow-runtime.ts`（Node 是唯一事实来源）。纯内存、无 IO：
//! 持久化（架构图文件、会话事件）与工具执行接线都在上层，不在本 crate。

use std::collections::HashMap;

use meow_store::harness_document::{builtin_seed, validate_document};
use meow_store::js::trim_js;
use serde_json::{Map, Value};

use crate::child::{ChildResult, GateVerdict, fail_reason, gate_verdict};
use crate::harness::{
    GateOnFail, HarnessGateStep, HarnessRoleOverride, WorkflowTier, derive_agent_prompt,
    derive_agent_tools, derive_gate_steps, derive_role_overrides, derive_tier_instructions,
};
use crate::run::{GateSlot, GateStatus, Lane, LaneStatus, Snapshot, SnapshotLane, WorkflowRun};
use crate::text::{clip, same_path, truncate_utf16};

/// T1 的隐式单 lane id。
pub const MAIN_LANE_ID: &str = "main";
/// 每 lane 修复回跳上限。
pub const DEFAULT_MAX_REPAIRS: u32 = 3;
/// admit 之前会被门禁拦住的变更类工具（metis `PERFORMANCE_ADMISSION_GATED_TOOLS` 的裁剪版）。
pub const GOVERNANCE_GATED_TOOLS: [&str; 11] = [
    "write_file",
    "edit_file",
    "multi_edit",
    "apply_patch",
    "delete_file",
    "move_file",
    "run_command",
    "task",
    "browser_navigate",
    "browser_click",
    "browser_type",
];

/// 构造参数（↔ `new WorkflowRuntime(options)`）。
#[derive(Clone, Debug, Default)]
pub struct WorkflowOptions {
    /// `undefined` / `null` → [`DEFAULT_MAX_REPAIRS`]。
    pub max_repairs: Option<i64>,
    /// `undefined` / `null` → `builtinHarnessSeed("standard")`。
    pub harness: Option<Value>,
}

/// `admit` 的结果：成功给报告，失败给错误，二者互斥。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AdmitOutcome {
    Admitted { report: String },
    Rejected { error: String },
}

impl AdmitOutcome {
    fn admitted(report: String) -> Self {
        Self::Admitted { report }
    }

    fn rejected(error: impl Into<String>) -> Self {
        Self::Rejected {
            error: error.into(),
        }
    }

    pub fn is_ok(&self) -> bool {
        matches!(self, Self::Admitted { .. })
    }

    pub fn report(&self) -> Option<&str> {
        match self {
            Self::Admitted { report } => Some(report),
            Self::Rejected { .. } => None,
        }
    }

    pub fn error(&self) -> Option<&str> {
        match self {
            Self::Admitted { .. } => None,
            Self::Rejected { error } => Some(error),
        }
    }

    /// 键序：`ok` 在前，随后 `report` 或 `error`。
    pub fn to_json(&self) -> Value {
        let mut map = Map::new();
        match self {
            Self::Admitted { report } => {
                map.insert("ok".to_owned(), Value::Bool(true));
                map.insert("report".to_owned(), Value::String(report.clone()));
            }
            Self::Rejected { error } => {
                map.insert("ok".to_owned(), Value::Bool(false));
                map.insert("error".to_owned(), Value::String(error.clone()));
            }
        }
        Value::Object(map)
    }
}

/// 门禁申请结果（↔ `GateOutcome`），`laneId` / `gateId` 只在产生迁移时出现。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GateOutcome {
    pub ok: bool,
    pub verdict: GateVerdict,
    pub lane_id: Option<String>,
    pub gate_id: Option<String>,
    pub message: String,
}

impl GateOutcome {
    fn none(message: impl Into<String>) -> Self {
        Self {
            ok: false,
            verdict: GateVerdict::None,
            lane_id: None,
            gate_id: None,
            message: message.into(),
        }
    }

    fn pass(lane_id: String, gate_id: String, message: String) -> Self {
        Self {
            ok: true,
            verdict: GateVerdict::Pass,
            lane_id: Some(lane_id),
            gate_id: Some(gate_id),
            message,
        }
    }

    fn fail(lane_id: String, gate_id: String, message: String) -> Self {
        Self {
            ok: true,
            verdict: GateVerdict::Fail,
            lane_id: Some(lane_id),
            gate_id: Some(gate_id),
            message,
        }
    }

    /// 键序：`ok, verdict, laneId, gateId, message`。
    pub fn to_json(&self) -> Value {
        let mut map = Map::new();
        map.insert("ok".to_owned(), Value::Bool(self.ok));
        map.insert(
            "verdict".to_owned(),
            Value::String(self.verdict.as_str().to_owned()),
        );
        if let Some(lane_id) = &self.lane_id {
            map.insert("laneId".to_owned(), Value::String(lane_id.clone()));
        }
        if let Some(gate_id) = &self.gate_id {
            map.insert("gateId".to_owned(), Value::String(gate_id.clone()));
        }
        map.insert("message".to_owned(), Value::String(self.message.clone()));
        Value::Object(map)
    }
}

/// 子代理 gate 申请（↔ `applyChildGate` 的入参）。
#[derive(Clone, Debug)]
pub struct ChildGateInput {
    pub lane_id: Option<String>,
    /// `AgentRole`；未知角色走「只认 completed + valid」的兜底。
    pub role: String,
    pub agent_id: String,
    pub child_result: ChildResult,
}

/// 治理运行时。
pub struct WorkflowRuntime {
    run: Option<WorkflowRun>,
    max_repairs: i64,
    steps: HashMap<String, Vec<HarnessGateStep>>,
    role_overrides: HashMap<String, HarnessRoleOverride>,
    agent_tools: Option<Vec<String>>,
    agent_prompt: Option<String>,
    tier_instructions: HashMap<String, String>,
}

impl Default for WorkflowRuntime {
    fn default() -> Self {
        Self::new(WorkflowOptions::default())
    }
}

impl WorkflowRuntime {
    pub fn new(options: WorkflowOptions) -> Self {
        let max_repairs = options
            .max_repairs
            .unwrap_or(i64::from(DEFAULT_MAX_REPAIRS));
        let harness = options.harness.unwrap_or_else(|| builtin_seed("standard"));
        let mut runtime = Self {
            run: None,
            max_repairs,
            steps: HashMap::new(),
            role_overrides: HashMap::new(),
            agent_tools: None,
            agent_prompt: None,
            tier_instructions: HashMap::new(),
        };
        runtime.apply_harness(&harness);
        runtime
    }

    fn apply_harness(&mut self, doc: &Value) {
        self.steps = derive_gate_steps(doc);
        self.role_overrides = derive_role_overrides(doc);
        self.agent_tools = derive_agent_tools(doc);
        self.agent_prompt = derive_agent_prompt(doc);
        self.tier_instructions = derive_tier_instructions(doc);
    }

    /// 换一张架构图：run 中拒绝（快照冻结），文档非法时保持原图不动。
    pub fn set_harness(&mut self, doc: &Value) -> bool {
        if self.run.as_ref().is_some_and(|run| !run.completed) {
            return false;
        }
        if !validate_document(doc).valid {
            return false;
        }
        self.apply_harness(doc);
        true
    }

    /// 角色节点的工具/提示词覆盖（未配置 = 用内置注册表）。
    pub fn role_override(&self, name: &str) -> Option<&HarnessRoleOverride> {
        self.role_overrides.get(name)
    }

    /// 主 Agent 节点的工具白名单覆盖（`None` = 跟随当前档位）。
    pub fn root_agent_tools(&self) -> Option<&[String]> {
        self.agent_tools.as_deref()
    }

    /// 主 Agent 节点的系统提示词覆盖（`None` = 用当前档位的提示词）。
    pub fn root_agent_prompt(&self) -> Option<&str> {
        self.agent_prompt.as_deref()
    }

    pub fn state(&self) -> Option<&WorkflowRun> {
        self.run.as_ref()
    }

    /// 还没 admit 过才拦截变更工具（admit 后门禁解除，靠 gate 管质量）。
    pub fn needs_admission(&self) -> bool {
        self.run.is_none()
    }

    pub fn active(&self) -> bool {
        self.run.as_ref().is_some_and(|run| !run.completed)
    }

    /// 全部未完成 lane 都已 blocked：继续催模型没有意义，该上报用户了。
    pub fn stalled(&self) -> bool {
        let Some(run) = &self.run else {
            return false;
        };
        if run.completed {
            return false;
        }
        let mut open = run
            .lanes
            .iter()
            .filter(|lane| lane.status != LaneStatus::Done)
            .peekable();
        open.peek().is_some() && open.all(|lane| lane.status == LaneStatus::Blocked)
    }

    /// 宿主续命循环条件：run 活跃且没被卡死。
    pub fn should_continue(&self) -> bool {
        self.active() && !self.stalled()
    }

    pub fn reset(&mut self) {
        self.run = None;
    }

    /// 结构化准入：tier 决定路线，门禁序列来自架构图（缺省 G4→G5→G6）。
    /// 校验失败 fail-closed，不建立 run。
    pub fn admit(&mut self, input: &Value) -> AdmitOutcome {
        if self.run.as_ref().is_some_and(|run| !run.completed) {
            return AdmitOutcome::rejected(
                "A governed run is already active. Finish its gates (see workflow context) before admitting a new task.",
            );
        }
        let Some(tier) = WorkflowTier::parse(input.get("tier")) else {
            return AdmitOutcome::rejected("tier must be one of \"T0\" | \"T1\" | \"T2\".");
        };
        let task_shape = input
            .get("task_shape")
            .and_then(Value::as_str)
            .map(trim_js)
            .unwrap_or_default()
            .to_owned();
        if task_shape.is_empty() {
            return AdmitOutcome::rejected("task_shape must be a non-empty string.");
        }

        let sequence: Vec<HarnessGateStep> =
            self.steps.get(tier.as_str()).cloned().unwrap_or_default();
        // 序列里每道门禁都必须有角色绑定（gate-role 边），否则没人能关它。
        for step in &sequence {
            if step.closed_by.is_empty() {
                return AdmitOutcome::rejected(format!(
                    "Architecture graph: gate \"{}\" ({}) has no gate-role binding; add a gate-role edge in the harness editor.",
                    step.id, step.name
                ));
            }
        }
        let route_text = if sequence.is_empty() {
            "no gates (architecture graph defines no tier-gate edges for this tier)".to_owned()
        } else {
            sequence
                .iter()
                .map(|step| format!("{}({}, by {})", step.id, step.name, step.closed_by))
                .collect::<Vec<_>>()
                .join(" → ")
        };

        if sequence.is_empty() {
            // 图上没有门禁：声明即完成（内置种子下即 T0；用户也可把 T1/T2 改成无门禁）。
            self.run = Some(WorkflowRun {
                tier,
                task_shape: task_shape.clone(),
                lanes: Vec::new(),
                completed: true,
            });
            return AdmitOutcome::admitted(format!(
                "Governed run admitted ({}, no gates): {}\nNo gates on this tier per the architecture graph — implement directly and verify before reporting done.{}",
                tier.as_str(),
                clip(&task_shape, 200),
                self.tier_prompt_suffix(tier)
            ));
        }

        if tier == WorkflowTier::T1 {
            if input.get("lanes").is_some_and(|value| !value.is_null()) {
                return AdmitOutcome::rejected(
                    "T1 runs on a single implicit lane; pass lanes only for T2.",
                );
            }
            self.run = Some(WorkflowRun {
                tier,
                task_shape: task_shape.clone(),
                lanes: vec![build_lane(
                    &self.steps,
                    MAIN_LANE_ID.to_owned(),
                    task_shape.clone(),
                    tier,
                    LaneExtras::default(),
                )],
                completed: false,
            });
            return AdmitOutcome::admitted(format!(
                "Governed run admitted (T1, single lane \"{}\"): {}\nRoute from the architecture graph: {}.\nDispatch gates with task(agent_type=<role>, lane_id=\"{}\"). Mutating tools are unblocked.{}",
                MAIN_LANE_ID,
                clip(&task_shape, 200),
                route_text,
                MAIN_LANE_ID,
                self.tier_prompt_suffix(tier)
            ));
        }

        // T2：显式 lanes + DAG。
        let Some(raw_lanes) = input.get("lanes").and_then(Value::as_array) else {
            return AdmitOutcome::rejected("T2 requires a non-empty lanes array.");
        };
        if raw_lanes.is_empty() {
            return AdmitOutcome::rejected("T2 requires a non-empty lanes array.");
        }
        let mut lanes: Vec<Lane> = Vec::new();
        let mut seen: Vec<String> = Vec::new();
        for raw in raw_lanes.iter().take(6) {
            let id = raw
                .get("id")
                .and_then(Value::as_str)
                .map(trim_js)
                .unwrap_or_default();
            if !valid_lane_id(id) {
                return AdmitOutcome::rejected(format!(
                    "lane id must match [a-z0-9][a-z0-9_-]{{0,40}}: got \"{id}\"."
                ));
            }
            let objective = raw
                .get("objective")
                .and_then(Value::as_str)
                .map(trim_js)
                .unwrap_or_default();
            if objective.is_empty() {
                return AdmitOutcome::rejected(format!(
                    "lane \"{id}\" needs a non-empty objective."
                ));
            }
            if seen.iter().any(|existing| existing == id) {
                return AdmitOutcome::rejected(format!("duplicate lane id \"{id}\"."));
            }
            seen.push(id.to_owned());
            lanes.push(build_lane(
                &self.steps,
                id.to_owned(),
                objective.to_owned(),
                tier,
                LaneExtras {
                    owned_paths: string_list(raw.get("owned_paths")),
                    verification_commands: string_list(raw.get("verification_commands")),
                    depends_on: string_list(raw.get("depends_on")),
                    status: Some(LaneStatus::Queued),
                },
            ));
        }
        for lane in &lanes {
            for dependency in &lane.depends_on {
                if !seen.iter().any(|id| id == dependency) {
                    return AdmitOutcome::rejected(format!(
                        "lane \"{}\" depends on unknown lane \"{}\".",
                        lane.id, dependency
                    ));
                }
            }
        }
        if has_cycle(&lanes) {
            return AdmitOutcome::rejected("lane depends_on graph has a cycle.");
        }
        // T2 并行安全：ownedPaths 两两不相交（metis findOverlappingOwnedPaths）。
        for left in 0..lanes.len() {
            for right in left + 1..lanes.len() {
                let overlap = lanes[left].owned_paths.iter().find(|path| {
                    lanes[right]
                        .owned_paths
                        .iter()
                        .any(|other| same_path(path, other))
                });
                if let Some(overlap) = overlap {
                    return AdmitOutcome::rejected(format!(
                        "lanes \"{}\" and \"{}\" both own \"{}\". T2 parallel lanes must not overlap.",
                        lanes[left].id, lanes[right].id, overlap
                    ));
                }
            }
        }

        self.run = Some(WorkflowRun {
            tier,
            task_shape: task_shape.clone(),
            lanes,
            completed: false,
        });
        let run = self.run.as_mut().expect("the run was just assigned");
        advance(run);
        let suffix = self.tier_prompt_suffix(tier);
        let run = self.run.as_ref().expect("the run was just assigned");
        let mut report = format!(
            "Governed run admitted (T2, {} lanes): {}\n",
            run.lanes.len(),
            clip(&task_shape, 200)
        );
        let lane_lines: Vec<String> = run
            .lanes
            .iter()
            .map(|lane| {
                let after = if lane.depends_on.is_empty() {
                    String::new()
                } else {
                    format!(" (after {})", lane.depends_on.join(", "))
                };
                format!(
                    "- {} [{}]{}: {}",
                    lane.id,
                    lane.status.as_str(),
                    after,
                    clip(&lane.objective, 120)
                )
            })
            .collect();
        report.push_str(&lane_lines.join("\n"));
        report.push_str(&format!(
            "\nGate sequence per lane from the architecture graph: {route_text}. Dispatch with task(..., lane_id=<id>). Mutating tools are unblocked.{suffix}"
        ));
        AdmitOutcome::admitted(report)
    }

    /// 根侧实现证据（T1）：当前待关门禁的绑定角色是 implementer 时，观测到 root 改了文件即过。
    pub fn note_root_mutation(&mut self, path: &str) -> Option<String> {
        let Self { run, steps, .. } = self;
        let run = run.as_mut()?;
        if run.completed || run.tier != WorkflowTier::T1 {
            return None;
        }
        let lane = run.lanes.first_mut()?;
        if lane.status != LaneStatus::Active {
            return None;
        }
        let pending = pending_gate(steps, run.tier, lane)?;
        if pending.closed_by != "implementer" {
            return None;
        }
        if let Some(slot) = lane.gate_mut(&pending.id) {
            slot.status = GateStatus::Passed;
            slot.closer = Some("root".to_owned());
        }
        Some(format!(
            "Gate {} passed (lane \"{}\"): root implementation observed changing {}.",
            pending.id, lane.id, path
        ))
    }

    /// 子代理 gate 申请：按架构图的角色绑定与序列执行，独立性 + 证据校验 + onFail 回跳。
    /// `verdict none` = 不适用于当前状态（消息说明原因），不产生迁移。
    pub fn apply_child_gate(&mut self, input: ChildGateInput) -> GateOutcome {
        let Self {
            run,
            steps,
            max_repairs,
            ..
        } = self;
        let max_repairs = *max_repairs;
        let Some(run) = run.as_mut() else {
            return GateOutcome::none("No active governed run; gate not recorded.");
        };
        if run.completed {
            return GateOutcome::none("No active governed run; gate not recorded.");
        }
        let lane_id = match input.lane_id {
            Some(lane_id) => lane_id,
            None => {
                if run.tier != WorkflowTier::T1 {
                    return GateOutcome::none(
                        "Governed run is T2: pass lane_id when dispatching gate roles.",
                    );
                }
                MAIN_LANE_ID.to_owned()
            }
        };
        if lane_id.is_empty() {
            return GateOutcome::none(
                "Governed run is T2: pass lane_id when dispatching gate roles.",
            );
        }
        let Some(index) = run.lanes.iter().position(|lane| lane.id == lane_id) else {
            return GateOutcome::none(format!("Unknown lane \"{lane_id}\"; gate not recorded."));
        };
        match run.lanes[index].status {
            LaneStatus::Done => {
                return GateOutcome::none(format!("Lane \"{lane_id}\" is already done."));
            }
            LaneStatus::Blocked => {
                return GateOutcome::none(format!(
                    "Lane \"{lane_id}\" is blocked (repair limit); report to the user."
                ));
            }
            LaneStatus::Queued => {
                return GateOutcome::none(format!(
                    "Lane \"{lane_id}\" has not started (dependencies pending)."
                ));
            }
            LaneStatus::Active => {}
        }
        let Some(pending) = pending_gate(steps, run.tier, &run.lanes[index]) else {
            return GateOutcome::none(format!("Lane \"{lane_id}\" has no pending gate."));
        };
        if pending.closed_by != input.role {
            return GateOutcome::none(format!(
                "Gate {} ({}) is closed by role \"{}\" per the architecture graph; dispatched role was \"{}\".",
                pending.id, pending.name, pending.closed_by, input.role
            ));
        }
        // 独立性：本门禁关账者 ≠ 该 lane 此前所有门禁的关账者。
        let previous_closers: Vec<&str> = {
            let lane = &run.lanes[index];
            let pending_index = lane
                .gate_order
                .iter()
                .position(|id| *id == pending.id)
                .unwrap_or(0);
            lane.gate_order[..pending_index]
                .iter()
                .filter_map(|id| lane.gate(id).and_then(|slot| slot.closer.as_deref()))
                .filter(|closer| !closer.is_empty())
                .collect()
        };
        if previous_closers.contains(&input.agent_id.as_str()) {
            return GateOutcome::none(format!(
                "Independence violated: the agent closing {} must differ from earlier gate closers of this lane.",
                pending.id
            ));
        }

        let lane = &mut run.lanes[index];
        if let Some(slot) = lane.gate_mut(&pending.id) {
            slot.closer = Some(input.agent_id.clone());
        }
        if gate_verdict(&input.role, &input.child_result) {
            lane.set_gate_status(&pending.id, GateStatus::Passed);
            match pending_gate(steps, run.tier, lane) {
                Some(next) => GateOutcome::pass(
                    lane_id.clone(),
                    pending.id.clone(),
                    format!(
                        "Gate {} passed for lane \"{}\". Next: {} ({}, by {}).",
                        pending.id, lane_id, next.id, next.name, next.closed_by
                    ),
                ),
                None => {
                    lane.status = LaneStatus::Done;
                    advance(run);
                    check_complete(run);
                    let message = format!(
                        "Gate {} passed for lane \"{}\" — lane done.",
                        pending.id, lane_id
                    );
                    GateOutcome::pass(lane_id, pending.id.clone(), message)
                }
            }
        } else {
            // fail → 按 gate 节点的 onFail 处理：block 直接阻塞；loop-to:<gate> 回跳返工。
            lane.repair_count += 1;
            let over_limit = i64::from(lane.repair_count) > max_repairs;
            let loop_target = pending
                .on_fail
                .as_ref()
                .and_then(GateOnFail::loop_target)
                .unwrap_or_default();
            let reset_from =
                if !loop_target.is_empty() && lane.gate_order.iter().any(|id| id == loop_target) {
                    loop_target.to_owned()
                } else {
                    lane.gate_order.first().cloned().unwrap_or_default()
                };
            let reason = fail_reason(&input.child_result);
            if over_limit || pending.on_fail.as_ref().is_some_and(GateOnFail::is_block) {
                lane.status = LaneStatus::Blocked;
                lane.reset_all_gates();
                let message = if over_limit {
                    format!(
                        "Gate {} failed for lane \"{}\" (reason: {}). Repair limit ({}) reached — lane blocked; report the blockage to the user.",
                        pending.id, lane_id, reason, max_repairs
                    )
                } else {
                    format!(
                        "Gate {} failed for lane \"{}\" (reason: {}). onFail=block — lane blocked; report the blockage to the user.",
                        pending.id, lane_id, reason
                    )
                };
                return GateOutcome::fail(lane_id.clone(), pending.id.clone(), message);
            }
            let reset_index = lane
                .gate_order
                .iter()
                .position(|id| *id == reset_from)
                .unwrap_or(0);
            let reset_ids: Vec<String> =
                lane.gate_order.iter().skip(reset_index).cloned().collect();
            for slot in &mut lane.gates {
                if reset_ids.contains(&slot.id) {
                    slot.status = GateStatus::Pending;
                    slot.closer = None;
                }
            }
            GateOutcome::fail(
                lane_id.clone(),
                pending.id.clone(),
                format!(
                    "Gate {} failed for lane \"{}\" (reason: {}). Rework: loop back to {} (repair {}/{}), then repeat the remaining gates.",
                    pending.id, lane_id, reason, reset_from, lane.repair_count, max_repairs
                ),
            )
        }
    }

    /// 当前推进提示：活动 lane、待关 gate、下一步建议；无活动 run 返回 `None`。
    pub fn frontier(&self) -> Option<String> {
        let run = self.run.as_ref()?;
        if run.completed {
            return None;
        }
        let mut lines = vec![format!(
            "Governed run (tier {}) active: {}",
            run.tier.as_str(),
            clip(&run.task_shape, 140)
        )];
        for lane in &run.lanes {
            let pending = pending_gate(&self.steps, run.tier, lane);
            let next = match lane.status {
                LaneStatus::Done => "done".to_owned(),
                LaneStatus::Blocked => "BLOCKED — tell the user".to_owned(),
                LaneStatus::Queued | LaneStatus::Active => match pending {
                    Some(step) => {
                        format!("await {} ({}, by {})", step.id, step.name, step.closed_by)
                    }
                    None => "await gates".to_owned(),
                },
            };
            lines.push(format!(
                "- lane {} [{}] {} (repairs {}/{})",
                lane.id,
                lane.status.as_str(),
                next,
                lane.repair_count,
                self.max_repairs
            ));
        }
        let done = run
            .lanes
            .iter()
            .filter(|lane| lane.status == LaneStatus::Done)
            .count();
        lines.push(format!(
            "Progress: {}/{} lanes done. Do not claim the task complete while any lane awaits a gate.",
            done,
            run.lanes.len()
        ));
        Some(lines.join("\n"))
    }

    /// UI/事件用的全量快照；无 run 返回 `None`。
    pub fn snapshot(&self) -> Option<Snapshot> {
        let run = self.run.as_ref()?;
        Some(Snapshot {
            tier: run.tier,
            task_shape: run.task_shape.clone(),
            completed: run.completed,
            lanes: run
                .lanes
                .iter()
                .map(|lane| SnapshotLane {
                    id: lane.id.clone(),
                    objective: lane.objective.clone(),
                    status: lane.status,
                    gates: lane
                        .gates
                        .iter()
                        .map(|slot| (slot.id.clone(), slot.status))
                        .collect(),
                    repair_count: lane.repair_count,
                })
                .collect(),
        })
    }

    /// 层级提示词块：tier 节点配了 instructions 才非空（拼在 admit 报告尾部）。
    fn tier_prompt_suffix(&self, tier: WorkflowTier) -> String {
        match self.tier_instructions.get(tier.as_str()) {
            Some(instructions) => format!("\nTier instructions: {instructions}"),
            None => String::new(),
        }
    }
}

/// 当前待关门禁：序列里第一道非 passed 的门禁。
fn pending_gate(
    steps: &HashMap<String, Vec<HarnessGateStep>>,
    tier: WorkflowTier,
    lane: &Lane,
) -> Option<HarnessGateStep> {
    let id = lane.pending_gate_id()?;
    steps
        .get(tier.as_str())?
        .iter()
        .find(|step| step.id == id)
        .cloned()
}

/// 依赖满足的 queued lane 转 active（只扫 queued，不递归）。
fn advance(run: &mut WorkflowRun) {
    for index in 0..run.lanes.len() {
        if run.lanes[index].status != LaneStatus::Queued {
            continue;
        }
        let dependencies = run.lanes[index].depends_on.clone();
        let all_done = dependencies.iter().all(|dependency| {
            run.lanes
                .iter()
                .any(|lane| lane.id == *dependency && lane.status == LaneStatus::Done)
        });
        if all_done {
            run.lanes[index].status = LaneStatus::Active;
        }
    }
}

/// 全部 lane 都 done 时 run 完成（空 lanes 不会把 run 判完成）。
fn check_complete(run: &mut WorkflowRun) {
    if !run.lanes.is_empty() && run.lanes.iter().all(|lane| lane.status == LaneStatus::Done) {
        run.completed = true;
    }
}

/// lane 构建时的可选字段。
#[derive(Default)]
struct LaneExtras {
    owned_paths: Vec<String>,
    verification_commands: Vec<String>,
    depends_on: Vec<String>,
    /// `None` → `active`（T1 隐式 lane）；T2 传 `Some(queued)`。
    status: Option<LaneStatus>,
}

fn build_lane(
    steps: &HashMap<String, Vec<HarnessGateStep>>,
    id: String,
    objective: String,
    tier: WorkflowTier,
    extras: LaneExtras,
) -> Lane {
    let gate_order: Vec<String> = steps
        .get(tier.as_str())
        .map(|list| list.iter().map(|step| step.id.clone()).collect())
        .unwrap_or_default();
    let mut gates: Vec<GateSlot> = Vec::new();
    for gate_id in &gate_order {
        if gates.iter().any(|slot| slot.id == *gate_id) {
            continue;
        }
        gates.push(GateSlot {
            id: gate_id.clone(),
            status: GateStatus::Pending,
            closer: None,
        });
    }
    Lane {
        id,
        objective,
        owned_paths: extras.owned_paths,
        verification_commands: extras.verification_commands,
        depends_on: extras.depends_on,
        status: extras.status.unwrap_or(LaneStatus::Active),
        gate_order,
        gates,
        repair_count: 0,
    }
}

/// `stringsOf`：只留非空字符串，trim 后截 300 码元，最多 12 条。
fn string_list(value: Option<&Value>) -> Vec<String> {
    let Some(Value::Array(items)) = value else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in items {
        let Some(text) = item.as_str() else {
            continue;
        };
        let trimmed = trim_js(text);
        if trimmed.is_empty() {
            continue;
        }
        out.push(truncate_utf16(trimmed, 300));
        if out.len() == 12 {
            break;
        }
    }
    out
}

/// `/^[a-z0-9][a-z0-9_-]{0,40}$/i` 的 ASCII 版本。
fn valid_lane_id(id: &str) -> bool {
    let mut characters = id.chars();
    let Some(first) = characters.next() else {
        return false;
    };
    if !first.is_ascii_alphanumeric() {
        return false;
    }
    let mut length = 1;
    for character in characters {
        if !(character.is_ascii_alphanumeric() || character == '_' || character == '-') {
            return false;
        }
        length += 1;
        if length > 41 {
            return false;
        }
    }
    true
}

/// `hasCycle`：三色 DFS，自依赖也算环。
fn has_cycle(lanes: &[Lane]) -> bool {
    fn visit(id: &str, lanes: &[Lane], state: &mut HashMap<String, u8>) -> bool {
        match state.get(id).copied().unwrap_or(0) {
            1 => return true,
            2 => return false,
            _ => {}
        }
        state.insert(id.to_owned(), 1);
        if let Some(lane) = lanes.iter().find(|lane| lane.id == id)
            && lane
                .depends_on
                .iter()
                .any(|dependency| visit(dependency, lanes, state))
        {
            return true;
        }
        state.insert(id.to_owned(), 2);
        false
    }
    let mut state: HashMap<String, u8> = HashMap::new();
    lanes.iter().any(|lane| visit(&lane.id, lanes, &mut state))
}
