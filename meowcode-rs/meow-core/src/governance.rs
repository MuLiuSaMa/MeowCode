//! 回合循环 ↔ 工作流治理（`src/agent/workflow-runtime.ts`）的适配层。
//!
//! 回合循环本身不认识 tier / lane / 门禁；这一层把 Node runtime 里散落在
//! `runPrompt` / `createLoopHooks` / `completeSubagent` 的治理动作收成对 [`TurnHost`]
//! 暴露的钩子：[`TurnHost::governance`][crate::turn::TurnHost::governance]。
//!
//! 对齐的 Node 位置：
//!
//! - 初始化：`runtime.ts:1113` `new WorkflowRuntime()`；`runtime.ts:3899-3901` 每个
//!   治理 run 开始前 `loadHarnessDocument(session.cwd)` → `workflow.setHarness(doc)`；
//! - 门禁拦截：`runtime.ts:5652-5664`（`createLoopHooks` 的 `beforeToolCall`）——
//!   `governanceApplies()` + `workflow.needsAdmission` + `GOVERNANCE_GATED_TOOLS`；
//! - 根侧实现证据：`runtime.ts:5616-5645`（`afterToolCall` 的 `noteRootMutation`）；
//! - 子 Agent 关账：`runtime.ts:6576-6605`（`completeSubagent` 的 `applyChildGate`）；
//!   契约角色结果：`child-result.ts` 的 normalize → 宿主观测合并 → fail-closed 校验；
//! - frontier 注入：`runtime.ts:4802-4806`（回合首请求）与 `5575-5578`（轮间
//!   `prepareNextTurn`）——都是**追加一条 ephemeral user 消息**，不改 system[0]
//!   （改系统提示会让整段前缀缓存失效）。

use std::collections::HashMap;

use meow_events::{
    AgentEventMeta, AgentRole, ChildResultPayload, EventPayload, GateVerdict as EventGateVerdict,
    JsNumber, MeowEvent, WorkflowAdmitted, WorkflowAdmittedLane, WorkflowGate, WorkflowRoadmap,
    WorkflowRoadmapLane, WorkflowTier as EventWorkflowTier,
};
use meow_session::json::{JsObject, JsValue};
use meow_workflow::{
    AdmitOutcome, ChildGateInput, ChildResult, ChildStatus, GOVERNANCE_GATED_TOOLS, GateOutcome,
    GateVerdict, Snapshot, WorkflowOptions, WorkflowRun, WorkflowRuntime, WorkflowTier,
};
use serde_json::{Map, Value, json};

/// `beforeToolCall` 的拦截文案（`runtime.ts:5657` 原文）。
pub const GOVERNANCE_GATE_REASON: &str = "governance gate — call admit first to declare the task shape (tier T0/T1/T2, lanes), then mutating tools unlock";

/// 治理模式（`GovernanceMode`）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GovernanceMode {
    Off,
    Goal,
    Always,
}

impl GovernanceMode {
    pub fn parse(value: &str) -> Self {
        match value {
            "off" => Self::Off,
            "always" => Self::Always,
            _ => Self::Goal,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Goal => "goal",
            Self::Always => "always",
        }
    }
}

/// 一个 runtime 的治理状态：模式 + 当前回合的 chat mode + 工作流状态机。
///
/// Node 里 `workflow` 挂在 `AgentRuntime` 上跨回合存活；Rust 侧由宿主持有本结构，
/// 回合循环只通过 [`crate::turn::TurnHost::governance`] 借用它，因此 admit 之后
/// 下一回合仍然能续同一张架构图。
pub struct Governance {
    mode: GovernanceMode,
    /// `turnChatMode ?? chatMode`：宿主按会话设置传入。
    chat_mode: String,
    workflow: WorkflowRuntime,
}

impl Governance {
    pub fn new(mode: GovernanceMode, chat_mode: impl Into<String>) -> Self {
        Self {
            mode,
            chat_mode: chat_mode.into(),
            workflow: WorkflowRuntime::new(WorkflowOptions::default()),
        }
    }

    /// 带架构图构造：`setHarness(doc)` 后再进入回合（对齐 `runPrompt` 开头的装载）。
    pub fn with_harness(
        mode: GovernanceMode,
        chat_mode: impl Into<String>,
        harness: &Value,
    ) -> Self {
        let mut governance = Self::new(mode, chat_mode);
        governance.workflow.set_harness(harness);
        governance
    }

    pub fn mode(&self) -> GovernanceMode {
        self.mode
    }

    /// 同步当前会话模式（Node `setSessionMode` 更新 `this.chatMode`，治理门禁按新模式判定）。
    pub fn set_chat_mode(&mut self, chat_mode: impl Into<String>) {
        self.chat_mode = chat_mode.into();
    }

    /// `governanceApplies()`：off 永不；always 恒生效；goal 仅 goal 模式。
    pub fn applies(&self) -> bool {
        match self.mode {
            GovernanceMode::Off => false,
            GovernanceMode::Always => true,
            GovernanceMode::Goal => self.chat_mode == "goal",
        }
    }

    pub fn workflow(&mut self) -> &mut WorkflowRuntime {
        &mut self.workflow
    }

    pub fn workflow_ref(&self) -> &WorkflowRuntime {
        &self.workflow
    }

    /// 主 Agent 工具白名单覆盖（架构图 `rootAgentTools`；`None` = 跟随档位）。
    pub fn root_agent_tools(&self) -> Option<&[String]> {
        self.workflow.root_agent_tools()
    }

    pub fn state(&self) -> Option<&WorkflowRun> {
        self.workflow.state()
    }

    pub fn active(&self) -> bool {
        self.workflow.active()
    }

    pub fn needs_admission(&self) -> bool {
        self.workflow.needs_admission()
    }

    pub fn frontier(&self) -> Option<String> {
        self.workflow.frontier()
    }

    pub fn snapshot(&self) -> Option<Snapshot> {
        self.workflow.snapshot()
    }

    /// `beforeToolCall`：admit 之前拦下变更类工具。返回 `None` = 放行。
    pub fn gate_reason(&self, tool: &str) -> Option<&'static str> {
        if !self.applies() || !self.workflow.needs_admission() {
            return None;
        }
        GOVERNANCE_GATED_TOOLS
            .contains(&tool)
            .then_some(GOVERNANCE_GATE_REASON)
    }

    pub fn admit(&mut self, input: &Value) -> AdmitOutcome {
        self.workflow.admit(input)
    }

    /// 根侧写文件的实现证据（`noteRootMutation`）：Node 只看 run 是否活跃，不再判治理档。
    pub fn note_root_mutation(&mut self, path: &str) -> Option<String> {
        self.workflow.note_root_mutation(path)
    }

    pub fn apply_child_gate(&mut self, input: ChildGateInput) -> GateOutcome {
        self.workflow.apply_child_gate(input)
    }
}

/// `admit` 的工具定义（`tools.ts:956` 的 `admitToolDefinition`，键序与字面量逐字节一致）。
///
/// Node 只给 `governance != "off"` 的根 runtime 动态挂载（`runtime.ts:2168-2170`，不进静态
/// `toolDefinitions`——只读会话/子 Agent 不为此付常驻 schema 预算）；`TurnPlan.tools` 里的
/// 位置在 MCP 动态定义之前（`[...base, admit, ...pluginTools]`）。
pub fn admit_tool_definition() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": "admit",
            "description":
                "Admit a governed task before mutating anything (required while gating is active). Declare the shape once; mutating tools unlock after it.",
            "parameters": {
                "type": "object",
                "properties": {
                    "tier": {
                        "type": "string",
                        "enum": ["T0", "T1", "T2"],
                        "description": "T0 = trivial, no gates; T1 = single lane; T2 = parallel lanes.",
                    },
                    "task_shape": {
                        "type": "string",
                        "description": "One sentence describing the deliverable.",
                    },
                    "lanes": {
                        "type": "array",
                        "description": "T2 only: parallel lanes with their own scope.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "id": { "type": "string", "description": "Stable lane id used as lane_id in task calls." },
                                "objective": { "type": "string" },
                                "owned_paths": {
                                    "type": "array",
                                    "items": { "type": "string" },
                                    "description": "Files this lane owns; parallel lanes must not overlap.",
                                },
                                "verification_commands": {
                                    "type": "array",
                                    "items": { "type": "string" },
                                    "description": "Commands the verifier should run.",
                                },
                                "depends_on": {
                                    "type": "array",
                                    "items": { "type": "string" },
                                    "description": "Lane ids that must finish first.",
                                },
                            },
                            "required": ["id", "objective"],
                            "additionalProperties": false,
                        },
                    },
                },
                "required": ["tier", "task_shape"],
                "additionalProperties": false,
            },
        },
    })
}

/// 门禁拦截后模型看到的工具回执（`agent-loop.ts` 的 `Tool call not executed: ${reason}.`）。
pub fn blocked_tool_output(reason: &str) -> String {
    format!("Tool call not executed: {reason}.")
}

/// `[plan]` / `[workflow]` 之外的轮间注入：frontier 提醒的完整消息体。
pub fn frontier_message(frontier: &str) -> String {
    format!("[workflow]\n{frontier}")
}

// ───────────────────────────── 事件构造 ─────────────────────────────

fn event_tier(tier: WorkflowTier) -> EventWorkflowTier {
    match tier {
        WorkflowTier::T0 => EventWorkflowTier::T0,
        WorkflowTier::T1 => EventWorkflowTier::T1,
        WorkflowTier::T2 => EventWorkflowTier::T2,
    }
}

fn event_role(role: &str) -> AgentRole {
    serde_json::from_value(Value::String(role.to_owned())).unwrap_or(AgentRole::General)
}

fn event_verdict(verdict: GateVerdict) -> EventGateVerdict {
    match verdict {
        GateVerdict::Fail => EventGateVerdict::Fail,
        _ => EventGateVerdict::Pass,
    }
}

/// `workflow_admitted` 事件（键序 = Node emit 点）。
pub fn admitted_event(session_id: &str, run: &WorkflowRun) -> MeowEvent {
    MeowEvent::new(EventPayload::WorkflowAdmitted(WorkflowAdmitted {
        session_id: session_id.to_owned(),
        tier: event_tier(run.tier),
        task_shape: run.task_shape.clone(),
        lanes: run
            .lanes
            .iter()
            .map(|lane| WorkflowAdmittedLane {
                id: lane.id.clone(),
                objective: lane.objective.clone(),
                status: lane.status.as_str().to_owned(),
                depends_on: lane.depends_on.clone(),
            })
            .collect(),
    }))
}

/// `workflow_gate` 事件；`agent_id` 由 meta 键原位序列化（Node 的 `{ ...event, agentId }`）。
pub fn gate_event(
    session_id: &str,
    lane_id: &str,
    gate: &str,
    verdict: GateVerdict,
    agent_id: Option<&str>,
    message: &str,
) -> MeowEvent {
    MeowEvent::with_meta(
        EventPayload::WorkflowGate(WorkflowGate {
            session_id: session_id.to_owned(),
            lane_id: lane_id.to_owned(),
            gate: gate.to_owned(),
            verdict: event_verdict(verdict),
            agent_id: agent_id.map(str::to_owned),
            message: message.to_owned(),
        }),
        AgentEventMeta::default(),
    )
}

/// `workflow_roadmap` 事件：全量快照（每次状态迁移后推一次，前端单一数据源）。
pub fn roadmap_event(session_id: &str, snapshot: &Snapshot) -> MeowEvent {
    MeowEvent::new(EventPayload::WorkflowRoadmap(WorkflowRoadmap {
        session_id: session_id.to_owned(),
        tier: event_tier(snapshot.tier),
        completed: snapshot.completed,
        lanes: snapshot
            .lanes
            .iter()
            .map(|lane| WorkflowRoadmapLane {
                id: lane.id.clone(),
                objective: lane.objective.clone(),
                status: lane.status.as_str().to_owned(),
                gates: meow_events::StringRecord::new(
                    lane.gates
                        .iter()
                        .map(|(id, status)| (id.clone(), status.as_str().to_owned()))
                        .collect(),
                ),
                repair_count: JsNumber::from(f64::from(lane.repair_count)),
            })
            .collect(),
    }))
}

/// `child_result` 事件（`runtime.ts:6616`）：宿主校验结论，与治理是否活跃无关。
pub fn child_result_event(
    session_id: &str,
    agent_id: &str,
    call_id: &str,
    role: &str,
    result: &ChildResult,
) -> MeowEvent {
    let payload = ChildResultPayload {
        status: child_status_str(result.status).to_owned(),
        valid: result.valid,
        invalid_reason: result.invalid_reason.clone(),
        summary: clip_text(&result.summary, 300),
        files_changed_count: JsNumber::from(result.files_changed.len() as f64),
        commands_count: JsNumber::from(result.commands.len() as f64),
        critical_findings: JsNumber::from(
            result
                .findings
                .iter()
                .filter(|finding| finding.severity == meow_workflow::Severity::Critical)
                .count() as f64,
        ),
    };
    MeowEvent::with_meta(
        EventPayload::ChildResult(meow_events::ChildResult {
            session_id: session_id.to_owned(),
            agent_id: agent_id.to_owned(),
            call_id: call_id.to_owned(),
            role: event_role(role),
            result: payload,
        }),
        AgentEventMeta::default(),
    )
}

// ───────────────────────────── 会话条目 ─────────────────────────────

/// `appendAdmission` 的载荷（`tier, taskShape, lanes[...]`）。
pub fn admission_entry(run: &WorkflowRun) -> JsValue {
    let mut root = JsObject::new();
    root.set("tier", JsValue::from(run.tier.as_str()));
    root.set("taskShape", JsValue::from(run.task_shape.as_str()));
    let lanes = run
        .lanes
        .iter()
        .map(|lane| {
            let mut entry = JsObject::new();
            entry.set("id", JsValue::from(lane.id.as_str()));
            entry.set("objective", JsValue::from(lane.objective.as_str()));
            entry.set("ownedPaths", string_array(&lane.owned_paths));
            entry.set(
                "verificationCommands",
                string_array(&lane.verification_commands),
            );
            entry.set("dependsOn", string_array(&lane.depends_on));
            JsValue::Object(entry)
        })
        .collect();
    root.set("lanes", JsValue::Array(lanes));
    JsValue::Object(root)
}

fn string_array(items: &[String]) -> JsValue {
    JsValue::Array(
        items
            .iter()
            .map(|item| JsValue::from(item.as_str()))
            .collect(),
    )
}

/// `appendGateReport` 的载荷。
pub fn gate_report_entry(
    lane_id: &str,
    gate: &str,
    verdict: GateVerdict,
    agent_id: &str,
    message: &str,
) -> JsValue {
    let mut entry = JsObject::new();
    entry.set("laneId", JsValue::from(lane_id));
    entry.set("gate", JsValue::from(gate));
    entry.set("verdict", JsValue::from(verdict.as_str()));
    entry.set("agentId", JsValue::from(agent_id));
    entry.set("message", JsValue::from(message));
    JsValue::Object(entry)
}

/// `appendChildResult` 的载荷：`summary` 截 600、证据清单各截 20 条。
pub fn child_result_entry(
    agent_id: &str,
    call_id: &str,
    role: &str,
    result: &ChildResult,
) -> JsValue {
    let mut entry = JsObject::new();
    entry.set("agentId", JsValue::from(agent_id));
    entry.set("callId", JsValue::from(call_id));
    entry.set("role", JsValue::from(role));
    let mut payload = JsObject::new();
    payload.set("status", JsValue::from(child_status_str(result.status)));
    payload.set("valid", JsValue::from(result.valid));
    if let Some(reason) = result.invalid_reason.as_deref().filter(|r| !r.is_empty()) {
        payload.set("invalidReason", JsValue::from(reason));
    }
    payload.set(
        "summary",
        JsValue::from(truncate_utf16(&result.summary, 600)),
    );
    payload.set(
        "filesChanged",
        string_array(
            &result
                .files_changed
                .iter()
                .take(20)
                .cloned()
                .collect::<Vec<_>>(),
        ),
    );
    payload.set(
        "commands",
        JsValue::Array(
            result
                .commands
                .iter()
                .take(20)
                .map(|command| {
                    let mut item = JsObject::new();
                    item.set("argv", JsValue::from(command.argv.as_str()));
                    item.set("exitCode", JsValue::from(command.exit_code as f64));
                    JsValue::Object(item)
                })
                .collect(),
        ),
    );
    payload.set("findingsCount", JsValue::from(result.findings.len() as f64));
    entry.set("payload", JsValue::Object(payload));
    JsValue::Object(entry)
}

// ───────────────────────────── 子 Agent 观测 ─────────────────────────────

/// 宿主观测到的一条命令（`argv` + 退出码；`ok` 近似 exitCode）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObservedCommand {
    pub argv: String,
    pub exit_code: i64,
}

/// 子 Agent 的宿主观测（`SubagentObservations`）。
#[derive(Clone, Debug, Default)]
pub struct ChildObservations {
    files_changed: Vec<String>,
    commands: Vec<ObservedCommand>,
    pending_commands: HashMap<String, String>,
}

impl ChildObservations {
    /// `tool_started`：记下 run_command 的 argv，等 `tool_finished` 配对。
    pub fn note_tool_started(&mut self, call_id: &str, tool: &str, input: &meow_events::JsValue) {
        if tool != "run_command" {
            return;
        }
        let Some(command) = input.value().get("command").and_then(Value::as_str) else {
            return;
        };
        let command = command.trim();
        if command.is_empty() {
            return;
        }
        self.pending_commands
            .insert(call_id.to_owned(), truncate_utf16(command, 300));
    }

    /// `tool_finished`：`ok` 近似 exitCode（治理门禁只关心「是否全 0」）。
    pub fn note_tool_finished(&mut self, call_id: &str, ok: bool) {
        if let Some(argv) = self.pending_commands.remove(call_id) {
            self.commands.push(ObservedCommand {
                argv,
                exit_code: if ok { 0 } else { 1 },
            });
        }
    }

    /// `onFileChange` 的观测侧：子 Agent 自己改的文件即 ground truth。
    pub fn note_file_changed(&mut self, path: &str) {
        if !self.files_changed.iter().any(|item| item == path) {
            self.files_changed.push(path.to_owned());
        }
    }

    pub fn files_changed(&self) -> &[String] {
        &self.files_changed
    }

    pub fn commands(&self) -> &[ObservedCommand] {
        &self.commands
    }
}

// ───────────────────────────── 子 Agent 结果契约 ─────────────────────────────

/// 受契约约束的角色（`CHILD_RESULT_ROLES`）。
pub const CHILD_RESULT_ROLES: [&str; 9] = [
    "implementer",
    "reviewer",
    "verifier",
    "scoper",
    "depth-prober",
    "fresh-verifier",
    "juror",
    "sweeper",
    "goal-checker",
];

/// 必须给出 checked 清单的评审类角色（`EVIDENCE_ROLES`）。
const EVIDENCE_ROLES: [&str; 6] = [
    "reviewer",
    "scoper",
    "depth-prober",
    "sweeper",
    "goal-checker",
    "juror",
];

fn child_status_str(status: ChildStatus) -> &'static str {
    match status {
        ChildStatus::Completed => "completed",
        ChildStatus::Failed => "failed",
        ChildStatus::Blocked => "blocked",
    }
}

fn is_child_result_role(role: &str) -> bool {
    CHILD_RESULT_ROLES.contains(&role)
}

/// `buildChildResult`：回合状态映射 → 报告归一化 → 宿主观测合并 → fail-closed 校验。
/// 非契约角色返回 `None`（父级只看自由文本报告）。
pub fn build_child_result(
    role: &str,
    report: &str,
    turn_status: &str,
    error: Option<&str>,
    observations: &ChildObservations,
) -> Option<ChildResult> {
    if !is_child_result_role(role) {
        return None;
    }
    let mut result = if turn_status == "completed" {
        normalize_child_result(report)
    } else if turn_status == "aborted" || turn_status == "interrupted" {
        let summary = truncate_utf16(report.trim(), 600);
        fallback_result(
            "blocked",
            if summary.is_empty() {
                "aborted before finishing".to_owned()
            } else {
                summary
            },
        )
    } else {
        let source = error
            .filter(|text| !text.trim().is_empty())
            .unwrap_or(report);
        let summary = truncate_utf16(source.trim(), 600);
        fallback_result(
            "failed",
            if summary.is_empty() {
                "failed".to_owned()
            } else {
                summary
            },
        )
    };
    result.files_changed = observations.files_changed.clone();
    result.commands = observations
        .commands
        .iter()
        .map(|command| meow_workflow::ChildCommand {
            argv: truncate_utf16(&command.argv, 300),
            exit_code: command.exit_code,
        })
        .collect();
    result.valid = true;
    result.invalid_reason = None;
    Some(validate_child_result(role, result))
}

fn fallback_result(status: &str, summary: String) -> ChildResult {
    ChildResult {
        status: match status {
            "blocked" => ChildStatus::Blocked,
            _ => ChildStatus::Failed,
        },
        summary,
        findings: Vec::new(),
        checked: Vec::new(),
        verdict: None,
        files_changed: Vec::new(),
        commands: Vec::new(),
        block_missing: false,
        valid: true,
        invalid_reason: None,
    }
}

fn normalize_child_result(report: &str) -> ChildResult {
    let text = report.trim();
    let fallback_summary = truncate_utf16(text, 600);
    let fallback = ChildResult {
        status: ChildStatus::Completed,
        summary: fallback_summary.clone(),
        findings: Vec::new(),
        checked: Vec::new(),
        verdict: None,
        files_changed: Vec::new(),
        commands: Vec::new(),
        block_missing: true,
        valid: true,
        invalid_reason: None,
    };
    let Some(block) = extract_json_block(report) else {
        return fallback;
    };
    let Ok(parsed) = serde_json::from_str::<Value>(&block) else {
        return fallback;
    };
    let Some(object) = parsed.as_object() else {
        return fallback;
    };
    let summary = object
        .get("summary")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| truncate_utf16(value, 600))
        .unwrap_or(fallback_summary);
    let verdict = object
        .get("verdict")
        .and_then(Value::as_str)
        .map(|value| value.trim().to_uppercase())
        .and_then(|value| match value.as_str() {
            "PASS" => Some(meow_workflow::ChildVerdict::Pass),
            "FAIL" => Some(meow_workflow::ChildVerdict::Fail),
            _ => None,
        });
    let mut status = normalize_status(object.get("status"));
    if verdict == Some(meow_workflow::ChildVerdict::Fail) && status == ChildStatus::Completed {
        status = ChildStatus::Failed;
    }
    ChildResult {
        status,
        summary,
        findings: normalize_findings(object.get("findings")),
        checked: normalize_checked(object.get("checked")),
        verdict,
        files_changed: Vec::new(),
        commands: Vec::new(),
        block_missing: false,
        valid: true,
        invalid_reason: None,
    }
}

fn normalize_status(value: Option<&Value>) -> ChildStatus {
    let text = value
        .and_then(Value::as_str)
        .map(|value| value.trim().to_lowercase())
        .unwrap_or_default();
    match text.as_str() {
        "completed" | "done" | "success" | "succeeded" | "passed" | "ok" => ChildStatus::Completed,
        "blocked" | "block" | "stuck" | "interrupted" => ChildStatus::Blocked,
        _ => ChildStatus::Failed,
    }
}

fn normalize_findings(value: Option<&Value>) -> Vec<meow_workflow::ChildFinding> {
    let Some(items) = value.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut findings = Vec::new();
    for raw in items.iter().take(20) {
        let Some(item) = raw.as_object() else {
            continue;
        };
        let message = item
            .get("message")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default();
        if message.is_empty() {
            continue;
        }
        let severity = match item
            .get("severity")
            .and_then(Value::as_str)
            .map(|value| value.trim().to_lowercase())
            .as_deref()
        {
            Some("critical") => meow_workflow::Severity::Critical,
            Some("major") => meow_workflow::Severity::Major,
            _ => meow_workflow::Severity::Minor,
        };
        let location = item
            .get("location")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(|value| truncate_utf16(value, 200));
        findings.push(meow_workflow::ChildFinding {
            severity,
            message: truncate_utf16(message, 400),
            location,
        });
    }
    findings
}

fn normalize_checked(value: Option<&Value>) -> Vec<String> {
    let Some(items) = value.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut seen = std::collections::HashSet::new();
    let mut checked = Vec::new();
    for raw in items.iter().take(20) {
        let Some(text) = raw.as_str().map(str::trim).filter(|text| !text.is_empty()) else {
            continue;
        };
        let item = truncate_utf16(text, 200);
        if !seen.insert(item.clone()) {
            continue;
        }
        checked.push(item);
    }
    checked
}

fn validate_child_result(role: &str, mut result: ChildResult) -> ChildResult {
    let invalid = |mut result: ChildResult, reason: &str| {
        result.valid = false;
        result.invalid_reason = Some(reason.to_owned());
        result
    };
    if result.block_missing {
        return invalid(result, "MISSING_RESULT_BLOCK");
    }
    if result.status != ChildStatus::Completed {
        if role == "reviewer" && result.status == ChildStatus::Failed && result.findings.is_empty()
        {
            return invalid(result, "REVIEW_FAILED_WITHOUT_FINDINGS");
        }
        return result;
    }
    if result.summary.trim().is_empty() {
        return invalid(result, "EMPTY_SUMMARY");
    }
    if role == "implementer" && result.files_changed.is_empty() {
        return invalid(result, "IMPLEMENTER_COMPLETED_WITHOUT_FILE_CHANGES");
    }
    if (role == "verifier" || role == "fresh-verifier") && result.commands.is_empty() {
        return invalid(result, "VERIFIER_COMPLETED_WITHOUT_COMMANDS");
    }
    if role == "juror" {
        match result.verdict {
            None => return invalid(result, "JUROR_MISSING_VERDICT"),
            Some(meow_workflow::ChildVerdict::Fail) => {
                return invalid(result, "JUROR_FAILED_CANNOT_COMPLETE");
            }
            Some(meow_workflow::ChildVerdict::Pass) => {}
        }
    }
    if EVIDENCE_ROLES.contains(&role) && result.checked.is_empty() {
        return invalid(result, "COMPLETED_WITHOUT_CHECKED_EVIDENCE");
    }
    result.valid = true;
    result
}

/// 提取最后一个 ```json 围栏块（`gi` 语义；空块也算块）。
fn extract_json_block(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let needle = b"```json";
    let mut cursor = 0;
    let mut last: Option<String> = None;
    while let Some(offset) = find_ascii_case_insensitive(bytes, cursor, needle) {
        let start = offset + needle.len();
        let rest = &text[start..];
        let content_start = rest
            .char_indices()
            .find(|(_, value)| !value.is_whitespace())
            .map(|(index, _)| index)
            .unwrap_or(rest.len());
        let Some(end_offset) = rest[content_start..].find("```") else {
            break;
        };
        let content_end = content_start + end_offset;
        last = Some(rest[content_start..content_end].trim().to_owned());
        cursor = start + content_end + 3;
    }
    last
}

fn find_ascii_case_insensitive(bytes: &[u8], from: usize, needle: &[u8]) -> Option<usize> {
    (from..bytes.len().saturating_sub(needle.len() - 1)).find(|offset| {
        bytes[*offset..*offset + needle.len()]
            .iter()
            .zip(needle)
            .all(|(left, right)| left.eq_ignore_ascii_case(right))
    })
}

/// `clipText`：`trim()` 后按 UTF-16 码元截断，截断时补一个省略号。
fn clip_text(text: &str, max: usize) -> String {
    let trimmed = text.trim();
    if trimmed.encode_utf16().count() > max {
        format!("{}…", truncate_utf16(trimmed, max))
    } else {
        trimmed.to_owned()
    }
}

/// `renderChildResult`：给父级模型的紧凑 JSON 块（宿主已校验）。
pub fn render_child_result(result: &ChildResult) -> String {
    let mut payload = Map::new();
    payload.insert(
        "status".to_owned(),
        Value::String(child_status_str(result.status).to_owned()),
    );
    payload.insert("valid".to_owned(), Value::Bool(result.valid));
    if let Some(reason) = result.invalid_reason.as_deref().filter(|r| !r.is_empty()) {
        payload.insert("invalidReason".to_owned(), Value::String(reason.to_owned()));
    }
    if let Some(verdict) = result.verdict {
        payload.insert(
            "verdict".to_owned(),
            Value::String(
                match verdict {
                    meow_workflow::ChildVerdict::Pass => "PASS",
                    meow_workflow::ChildVerdict::Fail => "FAIL",
                }
                .to_owned(),
            ),
        );
    }
    payload.insert("summary".to_owned(), Value::String(result.summary.clone()));
    if !result.checked.is_empty() {
        payload.insert("checked".to_owned(), json!(result.checked));
    }
    if !result.files_changed.is_empty() {
        payload.insert("filesChanged".to_owned(), json!(result.files_changed));
    }
    if !result.commands.is_empty() {
        let commands = result
            .commands
            .iter()
            .map(|command| json!({ "argv": command.argv, "exitCode": command.exit_code }))
            .collect::<Vec<_>>();
        payload.insert("commands".to_owned(), Value::Array(commands));
    }
    if !result.findings.is_empty() {
        let findings = result
            .findings
            .iter()
            .map(|finding| {
                let mut item = Map::new();
                item.insert(
                    "severity".to_owned(),
                    Value::String(
                        match finding.severity {
                            meow_workflow::Severity::Critical => "critical",
                            meow_workflow::Severity::Major => "major",
                            meow_workflow::Severity::Minor => "minor",
                        }
                        .to_owned(),
                    ),
                );
                item.insert("message".to_owned(), Value::String(finding.message.clone()));
                if let Some(location) = finding.location.as_deref().filter(|l| !l.is_empty()) {
                    item.insert("location".to_owned(), Value::String(location.to_owned()));
                }
                Value::Object(item)
            })
            .collect::<Vec<_>>();
        payload.insert("findings".to_owned(), Value::Array(findings));
    }
    format!(
        "Child result (host-verified):\n```json\n{}\n```",
        Value::Object(payload)
    )
}

/// `slice(0, max)` 的 UTF-16 码元语义（emoji 只切一半时留替换字符）。
pub fn truncate_utf16(text: &str, max: usize) -> String {
    meow_workflow::text_js::truncate_utf16(text, max)
}
