//! `run_command` 的宿主装配：把 `meow-tool-exec` 的工具语义接到回合宿主上。
//!
//! Node 侧这段夹在 `runtime.ts` 的 `executeToolCall`（`runToolWithSandboxEscape` →
//! `executeTool`）与 `tools.ts` 的 `runCommand` case 之间：宿主只负责「入参 → 执行选项」和
//! 「执行结果 → 工具回执」，截断、落盘、退出码与超时文案、沙箱拒绝判定都在
//! [`meow_tool_exec::run_command`] 里（那一层已经逐字节对齐 `src/agent/tools.ts`）。
//!
//! 与 Node 的对应关系：
//!
//! - **沙箱**：Node 第一次执行恒传 `sandbox: "enforce"`（`runToolWithSandboxEscape`），
//!   策略本身来自 `getSandboxSettings()`；这里同样恒传 [`SandboxOverride::Enforce`]，
//!   是否真的套沙箱由 `meow-sandbox` 的进程级单例决定（关闭时执行面自动跳过 runner，
//!   与 `src/agent/exec/shell.ts` 一致）。
//! - **中止**：宿主把 [`AbortFlag`](crate::turn_host::AbortFlag) 的 `Arc<AtomicBool>` 原样
//!   交给执行面——`run_command` 启动前看一次，`run_capture` 在等待期间轮询同一个旗标，
//!   所以 `should_abort()` 与命令被杀是同一份状态。
//! - **后台任务**：`job` 管理器由宿主注入（[`run_command_tool`] 的 `jobs` 参数，来自
//!   `meow_tool_exec::jobs::LocalJobManager`）。`background=true` 走
//!   [`meow_tool_exec::job_tools::start_background_command`]，`job` 工具走
//!   [`run_job_tool`]；宿主没有管理器时才回 Node 那句
//!   `Background jobs are not available in this environment.`。
//! - **沙箱逃逸重试**：Node 在沙箱拒绝后弹一次审批再以 `bypass` 重试；宿主的审批通道是同步的
//!   `TurnHost::approve`，而且这条审批刻意不经过普通工具审批（`awaitSandboxEscape`），
//!   所以这里不做自动 `bypass`——拒绝结果原样回给模型，等交互审批接上再补。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use meow_core::tools::{ApprovalLogRecord, ToolCallInput, ToolOutcome, ToolRunner as Runner};
use meow_tool_exec::job_tools::{execute_job_tool_with_abort, start_background_command};
use meow_tool_exec::jobs::JobManager;
use meow_tool_exec::run_command::{RunCommandOptions, run_command};
use meow_tool_exec::shell::SandboxOverride;
use serde_json::Value;

use crate::diagnostics_writer::DiagnosticsWriter;

/// `tools.ts` 在没有 job 管理器时的 `background=true` 回执。
const NO_JOBS: &str = "Background jobs are not available in this environment.";

/// 执行一次 `run_command` 调用。
///
/// `aborted` 与宿主的 `TurnHost::aborted` 是同一个旗标；`workspace` 是命令的 cwd，也是
/// 沙箱写边界的根。
pub fn run_command_tool(
    workspace: &Path,
    call: &ToolCallInput,
    aborted: Arc<AtomicBool>,
    jobs: Option<&Arc<dyn JobManager>>,
) -> ToolOutcome {
    run_command_tool_with(workspace, call, aborted, jobs, false)
}

/// 同上，但可以指定首跑的沙箱档：`bypass = true` 是沙箱逃逸批准后的重跑
/// （[`meow_core::sandbox_escape`] 的 `run(true)`）。
pub fn run_command_tool_with(
    workspace: &Path,
    call: &ToolCallInput,
    aborted: Arc<AtomicBool>,
    jobs: Option<&Arc<dyn JobManager>>,
    bypass: bool,
) -> ToolOutcome {
    let args = parse_arguments(&call.arguments);
    let command = args
        .get("command")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if args.get("background").and_then(Value::as_bool) == Some(true) {
        let Some(jobs) = jobs else {
            return ToolOutcome::text(NO_JOBS, false);
        };
        let cwd = workspace.to_string_lossy().to_string();
        let result = start_background_command(jobs.as_ref(), command, &cwd);
        return ToolOutcome::text(result.output, result.ok);
    }
    let sandbox = if bypass {
        SandboxOverride::Bypass
    } else {
        SandboxOverride::Enforce
    };
    let result = run_command(
        workspace,
        command,
        RunCommandOptions {
            timeout_ms: args.get("timeout_ms"),
            sandbox: Some(sandbox),
            aborted: Some(aborted),
            jobs: jobs.map(Arc::clone),
        },
    );
    // `sandboxDenial` 只给 `sandbox_escape` 判定用，不拼进模型可见输出。
    ToolOutcome::text(result.output, result.ok).with_denial(result.sandbox_denial)
}

/// 执行一次 `run_code` 调用（`tools.ts:1681` → `runCodeInSandbox`）。
pub fn run_code_tool(
    workspace: &Path,
    call: &ToolCallInput,
    aborted: Arc<AtomicBool>,
    jobs: Option<&Arc<dyn JobManager>>,
    approval_mode: &str,
) -> ToolOutcome {
    run_code_tool_in_mode(workspace, call, aborted, jobs, approval_mode, "chat")
}

/// 同上，但带会话模式（`chat` / `plan` / `goal`）。
///
/// 桥接与门禁按 Node `runCodeHostTool`（`runtime.ts:8477`）的口径：
/// - **`ask` 不桥接**：Node 的桥每次调用都 `awaitApproval`，runner 层没有审批通道，
///   硬桥接等于在 ask 会话里绕过审批；这一档继续只跑只读子集。
/// - **计划模式**：写类工具的全部目标路径都落在 `<workspace>/plans/` 内才放行
///   （`withinPlansDir`），命令一律拒绝（`planModeRejection`）；plan 模式本身不需要审批。
/// - **`read-only`**：逐调用回 Node 那句 `Tool X blocked: the session is in read-only mode.`
pub fn run_code_tool_in_mode(
    workspace: &Path,
    call: &ToolCallInput,
    aborted: Arc<AtomicBool>,
    jobs: Option<&Arc<dyn JobManager>>,
    approval_mode: &str,
    chat_mode: &str,
) -> ToolOutcome {
    run_code_tool_with_approval(
        workspace,
        call,
        aborted,
        jobs,
        approval_mode,
        chat_mode,
        None,
    )
}

/// 桥接审批通道：`run_code` 里的写 / 命令要逐调用走审批时由宿主注入。
pub struct BridgeApproval {
    pub session_id: String,
    pub parent_call_id: String,
    pub decider: Arc<
        dyn Fn(&meow_core::approval::ApprovalRequest) -> meow_core::approval::ApprovalDecision
            + Send
            + Sync,
    >,
    pub emitter: Arc<dyn Fn(&Value) + Send + Sync>,
    /// 子 Agent 来源元数据（桥接审批不经过 `SubagentHost`，由这里补进线上事件）。
    pub meta: meow_events::AgentEventMeta,
    /// 桥接审批的会话日志记录（`approval_requested` / `approval`）：runner 拿不到
    /// `SessionStore`，先排进这条共享队列，由 `meow-core` 在 `execute` 返回后收割写盘。
    pub records: Option<Arc<Mutex<Vec<ApprovalLogRecord>>>>,
    /// 宿主的诊断写入侧：桥接审批事件不经 `TurnHost::emit`，这里补上 `on_event`。
    pub diagnostics: Option<DiagnosticsWriter>,
}

impl Clone for BridgeApproval {
    fn clone(&self) -> Self {
        Self {
            session_id: self.session_id.clone(),
            parent_call_id: self.parent_call_id.clone(),
            decider: Arc::clone(&self.decider),
            emitter: Arc::clone(&self.emitter),
            meta: self.meta.clone(),
            records: self.records.clone(),
            diagnostics: self.diagnostics.clone(),
        }
    }
}

pub fn run_code_tool_with_approval(
    workspace: &Path,
    call: &ToolCallInput,
    aborted: Arc<AtomicBool>,
    jobs: Option<&Arc<dyn JobManager>>,
    approval_mode: &str,
    chat_mode: &str,
    approval: Option<&BridgeApproval>,
) -> ToolOutcome {
    run_code_tool_with_approval_policy(
        workspace,
        call,
        aborted,
        jobs,
        approval_mode,
        chat_mode,
        approval,
        false,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn run_code_tool_with_approval_policy(
    workspace: &Path,
    call: &ToolCallInput,
    aborted: Arc<AtomicBool>,
    jobs: Option<&Arc<dyn JobManager>>,
    approval_mode: &str,
    chat_mode: &str,
    approval: Option<&BridgeApproval>,
    deny_host_writes: bool,
) -> ToolOutcome {
    let args: Value = serde_json::from_str(&call.arguments)
        .ok()
        .filter(Value::is_object)
        .unwrap_or_else(|| Value::Object(serde_json::Map::new()));
    let code = args
        .get("code")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let allow_outside = approval_mode == "full";
    // 有审批通道时 `ask` 档也桥接（逐调用问）；没有通道就维持「ask 不桥接」。
    let bridgeable = approval_mode != "ask" || approval.is_some();
    let host_tool_bridge: Option<meow_tool_exec::HostToolBridge> = bridgeable.then(|| {
        let workspace = workspace.to_path_buf();
        let bridge_abort = aborted.clone();
        let jobs = jobs.cloned();
        let approval_mode = approval_mode.to_owned();
        let chat_mode = chat_mode.to_owned();
        let approval = approval.cloned();
        let sequence = Arc::new(AtomicU64::new(0));
        let bridge: meow_tool_exec::HostToolBridge = Arc::new(
            move |tool: &str, bridge_args: serde_json::Map<String, Value>| {
                // `bridgeCallSeq`（`runtime.ts:8483`）：每次桥接子调用先取序号，审批事件与
                // 会话条目共用同一个 `callId`（`<parent>:host:<seq>`），被门禁提前拒绝的
                // 调用同样占一个号（与 Node 的自增位置一致）。
                let bridge_call_id = approval.as_ref().map(|channel| {
                    let seq = sequence.fetch_add(1, Ordering::Relaxed) + 1;
                    format!("{}:host:{seq}", channel.parent_call_id)
                });
                // 验证角色（verifier / fresh-verifier）的写后门：run_code 的
                // meow.write/edit/multiEdit 走的就是这里；不拦的话 full 模式下能先改绿再 PASS。
                if deny_host_writes && tool != "run_command" {
                    return Ok(meow_tool_exec::HostToolResult {
                        ok: false,
                        output: format!(
                            "Tool {tool} blocked: this agent role may run checks but must not modify files. Report the failure instead of fixing it."
                        ),
                    });
                }
                let plan_paths = if chat_mode == "plan" && is_writable_root_tool(tool) {
                    within_plans_dir(&workspace, tool, &bridge_args)
                } else {
                    None
                };
                if chat_mode == "plan" && plan_paths.is_none() {
                    return Ok(meow_tool_exec::HostToolResult {
                        ok: false,
                        output: plan_mode_rejection(tool),
                    });
                }
                if approval_mode == "read-only" && plan_paths.is_none() {
                    return Ok(meow_tool_exec::HostToolResult {
                        ok: false,
                        output: read_only_rejection(tool),
                    });
                }
                let input_value = Value::Object(bridge_args.clone());
                let writable_target = !is_writable_root_tool(tool)
                    || writable_paths(tool, &bridge_args).iter().all(|target| {
                        meow_store::paths::resolve_within_workspace(&workspace, Path::new(target))
                            .is_ok()
                    });
                let command_risk = if tool == "run_command" {
                    meow_approval::assess_command_risk(
                        bridge_args.get("command").and_then(Value::as_str).unwrap_or(""),
                    )
                } else {
                    None
                };
                let command = bridge_args
                    .get("command")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                // 项目命令 policy：deny 直接拒；ask 强制审批；allow 且风险非 high 才放行。
                let policy_decision = if tool == "run_command" {
                    load_command_policy(&workspace)
                        .and_then(|policy| meow_approval::match_command_policy(&policy, command))
                } else {
                    None
                };
                if let Some(decision) = policy_decision.as_ref().filter(|decision| {
                    decision.action == meow_approval::CommandPolicyAction::Deny
                }) {
                    let reason = match decision.rule.reason.as_deref() {
                        Some(reason) => format!(": {reason}"),
                        None => ".".to_owned(),
                    };
                    return Ok(meow_tool_exec::HostToolResult {
                        ok: false,
                        output: format!(
                            "Tool {tool} rejected by project policy \"{}\"{reason}",
                            decision.rule.id
                        ),
                    });
                }
                let force_delete_confirm = tool == "run_command"
                    && {
                        let settings = meow_sandbox::get_sandbox_settings();
                        settings.enabled && settings.confirm_delete
                    }
                    && meow_approval::is_file_deletion_command(command);
                let force_background_confirm = tool == "run_command"
                    && bridge_args.get("background").and_then(Value::as_bool) == Some(true)
                    && approval_mode != "full";
                let force_git_confirm = tool == "git"
                    && meow_tool_misc::git::is_force_approval_git_action(&input_value);
                let force_confirm =
                    force_delete_confirm || force_background_confirm || force_git_confirm;
                let risk_high = command_risk
                    .as_ref()
                    .is_some_and(|risk| matches!(risk.level, meow_approval::CommandRiskLevel::High));
                // 计划模式的 plans/ 写入不需要审批；其余按 Node 的顺序逐条判「要不要问」。
                let mut needs_ask = plan_paths.is_none();
                // 免审批分支落 `appendApproval` 时带的 `reason`（policy / auto 原因 / rule）；
                // forceConfirm 与普通 ask 分支不带。
                let mut approval_reason: Option<&'static str> = None;
                // 询问分支决定后的 `reason`：policy ask 分支带 "policy"，其余不带
                // （`runtime.ts:8567/8583/8631`）。
                let mut ask_reason: Option<&'static str> = None;
                if needs_ask {
                    let policy_asks = policy_decision.as_ref().is_some_and(|decision| {
                        decision.action == meow_approval::CommandPolicyAction::Ask
                    });
                    let policy_allows = policy_decision.as_ref().is_some_and(|decision| {
                        decision.action == meow_approval::CommandPolicyAction::Allow
                    }) && !risk_high;
                    let auto_reason =
                        auto_approval_reason(tool, writable_target, command_risk.as_ref());
                    let remembered = !force_confirm
                        && !risk_high
                        && meow_core::approval::try_remembered_rule(
                            &workspace,
                            tool,
                            &input_value,
                            command_risk.as_ref(),
                            allow_outside,
                        )
                        .is_some();
                    if force_confirm || policy_asks {
                        // 保持要问
                        ask_reason = (!force_confirm && policy_asks).then_some("policy");
                    } else if policy_allows {
                        needs_ask = false;
                        approval_reason = Some("policy");
                    } else if approval_mode == "full" {
                        needs_ask = false;
                    } else if approval_mode == "auto" && auto_reason.is_some() {
                        needs_ask = false;
                        approval_reason = auto_reason;
                    } else if remembered {
                        needs_ask = false;
                        approval_reason = Some("rule");
                    }
                }
                if needs_ask {
                    match approval.as_ref() {
                        None => {
                            // 没有审批通道：auto 维持既有行为（直接执行），其余档 fail closed。
                            if approval_mode != "auto" {
                                return Ok(meow_tool_exec::HostToolResult {
                                    ok: false,
                                    output: format!(
                                        "Tool {tool} blocked: approval is required but no approval channel is available."
                                    ),
                                });
                            }
                        }
                        Some(channel) => {
                            let call_id = bridge_call_id
                                .clone()
                                .expect("a bridge channel always allocates a call id");
                            let targets = if meow_core::approval::is_writable_root_tool(tool) {
                                meow_core::approval::approval_target_files(
                                    &workspace,
                                    tool,
                                    &input_value,
                                    allow_outside,
                                )
                            } else {
                                Vec::new()
                            };
                            let versions = meow_core::approval::capture_versions(&targets);
                            let diff =
                                meow_core::approval::preview_diff(tool, &input_value, &workspace);
                            let mut request = meow_core::approval::ApprovalRequest {
                                call_id: call_id.clone(),
                                session_id: channel.session_id.clone(),
                                workspace: Some(workspace.to_string_lossy().to_string()),
                                parent_session_id: channel.meta.parent_session_id.clone(),
                                agent_id: channel.meta.agent_id.clone(),
                                agent_description: channel.meta.agent_description.clone(),
                                tool: tool.to_owned(),
                                input: input_value.clone(),
                                diff: diff.clone(),
                                risk: command_risk
                                    .as_ref()
                                    .map(meow_core::approval::event_risk),
                                stale: false,
                                hook_reason: None,
                                sandbox_escape: None,
                            };
                            // `appendApprovalRequested`（`awaitApproval` 里、发事件之前）。
                            push_approval_record(
                                channel,
                                ApprovalLogRecord::Requested {
                                    call_id: call_id.clone(),
                                    tool: tool.to_owned(),
                                    input: input_value.clone(),
                                    diff: diff.clone(),
                                    risk: command_risk.clone(),
                                },
                            );
                            emit_event(
                                channel,
                                &meow_core::approval::approval_required_event_with_risk(
                                    &request,
                                    diff.as_deref(),
                                    command_risk.as_ref(),
                                ),
                            );
                            let mut decision = (channel.decider)(&request);
                            let mut rechecked = false;
                            if decision.is_approved() && !targets.is_empty() {
                                let current = meow_core::approval::capture_versions(&targets);
                                if current != versions {
                                    // 文件在审批期间被外部改动：重算预览并只重问一次。
                                    rechecked = true;
                                    let diff = meow_core::approval::preview_diff(
                                        tool,
                                        &input_value,
                                        &workspace,
                                    );
                                    request.diff = diff.clone();
                                    push_approval_record(
                                        channel,
                                        ApprovalLogRecord::Requested {
                                            call_id: call_id.clone(),
                                            tool: tool.to_owned(),
                                            input: input_value.clone(),
                                            diff: diff.clone(),
                                            risk: command_risk.clone(),
                                        },
                                    );
                                    emit_event(
                                        channel,
                                        &meow_core::approval::approval_required_event_with_risk(
                                            &request,
                                            diff.as_deref(),
                                            command_risk.as_ref(),
                                        ),
                                    );
                                    decision = (channel.decider)(&request);
                                    if decision.is_approved()
                                        && meow_core::approval::capture_versions(&targets)
                                            != current
                                    {
                                        emit_event(
                                            channel,
                                            &meow_core::approval::approval_resolved_event(
                                                &channel.session_id,
                                                &call_id,
                                                &meow_core::approval::ApprovalDecision::Denied {
                                                    feedback: None,
                                                },
                                            ),
                                        );
                                        push_approval_record(
                                            channel,
                                            ApprovalLogRecord::Resolved {
                                                call_id: call_id.clone(),
                                                tool: tool.to_owned(),
                                                input: input_value.clone(),
                                                approved: false,
                                                reason: Some("stale".to_owned()),
                                            },
                                        );
                                        return Ok(meow_tool_exec::HostToolResult {
                                            ok: false,
                                            output: "The target file kept changing while the approval was open, so nothing was written. Re-read the file and retry.".to_owned(),
                                        });
                                    }
                                }
                            }
                            let aborted_now = !decision.is_approved()
                                && bridge_abort.load(std::sync::atomic::Ordering::SeqCst);
                            emit_event(
                                channel,
                                &meow_core::approval::approval_resolved_event_by(
                                    &channel.session_id,
                                    &call_id,
                                    &decision,
                                    if aborted_now {
                                        meow_events::ApprovalBy::Abort
                                    } else {
                                        meow_events::ApprovalBy::User
                                    },
                                ),
                            );
                            if decision.is_approved() && !rechecked && !force_confirm {
                                if let Some(scope) = decision.remember_scope() {
                                    // 规则写入失败不打断回合（Node `.catch(() => undefined)`）。
                                    let _ = meow_core::approval::remember_approval(
                                        &workspace,
                                        tool,
                                        &input_value,
                                        scope,
                                        &targets,
                                        &versions,
                                    );
                                }
                            }
                            // `appendApproval`：policy ask 分支带 `reason: "policy"`，
                            // forceConfirm 与普通 ask 不带（`runtime.ts:8567/8583/8631`）。
                            push_approval_record(
                                channel,
                                ApprovalLogRecord::Resolved {
                                    call_id: call_id.clone(),
                                    tool: tool.to_owned(),
                                    input: input_value.clone(),
                                    approved: decision.is_approved(),
                                    reason: if rechecked {
                                        Some("stale_rechecked".to_owned())
                                    } else if aborted_now {
                                        Some("aborted".to_owned())
                                    } else {
                                        ask_reason.map(str::to_owned)
                                    },
                                },
                            );
                            if !decision.is_approved() {
                                return Ok(meow_tool_exec::HostToolResult {
                                    ok: false,
                                    output: denial_output(&decision),
                                });
                            }
                        }
                    }
                } else if plan_paths.is_none() {
                    // 免审批分支同样落一条 `appendApproval`（policy allow / full / auto /
                    // 已记住的规则）；计划模式的 plans/ 写入不落（Node 的 `planPaths !== null`
                    // 直接短路全部分支）。
                    if let (Some(channel), Some(call_id)) = (approval.as_ref(), bridge_call_id.as_ref())
                    {
                        push_approval_record(
                            channel,
                            ApprovalLogRecord::Resolved {
                                call_id: call_id.clone(),
                                tool: tool.to_owned(),
                                input: input_value.clone(),
                                approved: true,
                                reason: approval_reason.map(str::to_owned),
                            },
                        );
                    }
                }
                let call = ToolCallInput {
                    id: String::new(),
                    name: tool.to_owned(),
                    arguments: input_value.to_string(),
                };
                let outcome = if tool == "run_command" {
                    run_command_tool_with(
                        &workspace,
                        &call,
                        bridge_abort.clone(),
                        jobs.as_ref(),
                        false,
                    )
                } else {
                    let mut runner = meow_core::tools_write::WriteRunner::new(workspace.clone());
                    runner.allow_outside_workspace = allow_outside;
                    Runner::execute(&runner, &call)
                };
                Ok(meow_tool_exec::HostToolResult {
                    ok: outcome.ok,
                    output: outcome.output,
                })
            },
        );
        bridge
    });
    let result = meow_tool_exec::run_code_in_sandbox(meow_tool_exec::CodeModeInput {
        workspace: workspace.to_path_buf(),
        code,
        allow_outside_workspace: allow_outside,
        aborted: Some(aborted),
        host_tool_bridge,
        timeout_ms: None,
    });
    ToolOutcome::text(result.output, result.ok)
}

/// `WRITABLE_ROOT_TOOLS`（`runtime.ts:508`）：目标路径可校验的写类工具。
pub(crate) fn is_writable_root_tool(tool: &str) -> bool {
    matches!(
        tool,
        "write_file" | "edit_file" | "multi_edit" | "delete_file" | "move_file" | "apply_patch"
    )
}

/// `writablePaths`（`runtime.ts:562`）：这次调用要动的全部路径。
pub(crate) fn writable_paths(tool: &str, args: &serde_json::Map<String, Value>) -> Vec<String> {
    if tool == "multi_edit" {
        let paths = meow_patch::multi_edit_paths(Some(&Value::Object(args.clone())));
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

/// `withinPlansDir`（`runtime.ts:585`）：全部路径 realpath 后都在 `<workspace>/plans` 内才放行。
pub(crate) fn within_plans_dir(
    workspace: &Path,
    tool: &str,
    args: &serde_json::Map<String, Value>,
) -> Option<Vec<PathBuf>> {
    let paths = writable_paths(tool, args);
    if paths.is_empty() {
        return None;
    }
    let plans_root = workspace.join("plans");
    let mut resolved = Vec::with_capacity(paths.len());
    for target in paths {
        let full =
            meow_store::paths::resolve_within_workspace(workspace, Path::new(&target)).ok()?;
        if !meow_store::paths::is_within_workspace(&plans_root, &full) {
            return None;
        }
        resolved.push(full);
    }
    Some(resolved)
}

/// `loadCommandPolicy`（`command-policy.ts:141`）：`.meowcode/policy.json`；读不到或解析失败按空策略。
///
/// Node 会保留上一次的好快照并告警；这里没有缓存，直接按空策略处理（更保守）。
fn load_command_policy(workspace: &Path) -> Option<meow_approval::CommandPolicy> {
    let raw = std::fs::read_to_string(workspace.join(".meowcode").join("policy.json")).ok()?;
    meow_approval::parse_command_policy(&raw).ok()
}

/// `autoApprovalReason`（`runtime.ts:534`）：`COMMAND_RISK_POLICY` 当前所有类别都是 `ask`。
fn auto_approval_reason(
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

/// `denialOutput`（`runtime.ts:960`）
pub(crate) fn denial_output(decision: &meow_core::approval::ApprovalDecision) -> String {
    const GUIDANCE: &str = " Do not retry this call unchanged or bypass a denial with another tool; if independent work remains, continue it.";
    match decision {
        meow_core::approval::ApprovalDecision::Denied {
            feedback: Some(reason),
        } => format!("User denied this tool call. Reason: {reason}{GUIDANCE}"),
        _ => format!("User denied this tool call.{GUIDANCE}"),
    }
}

pub(crate) fn emit_event(channel: &BridgeApproval, event: &meow_events::MeowEvent) {
    // 桥接审批事件不进 `TurnHost::emit`，诊断要在这里补一次（宿主 emit 的同款顺序）。
    if let Some(diagnostics) = channel.diagnostics.as_ref() {
        diagnostics.on_event(event);
    }
    if let Ok(mut value) = serde_json::from_str::<Value>(&event.to_json_string()) {
        if let Some(object) = value.as_object_mut() {
            if let Some(agent_id) = channel.meta.agent_id.as_deref() {
                object.insert("agentId".to_owned(), Value::from(agent_id.to_owned()));
            }
            if let Some(parent_session_id) = channel.meta.parent_session_id.as_deref() {
                object.insert(
                    "parentSessionId".to_owned(),
                    Value::from(parent_session_id.to_owned()),
                );
            }
            if let Some(agent_description) = channel.meta.agent_description.as_deref() {
                object.insert(
                    "agentDescription".to_owned(),
                    Value::from(agent_description.to_owned()),
                );
            }
        }
        (channel.emitter)(&value);
    }
}

/// 把一条桥接审批记录排进共享队列（没有队列时什么也不做）。
pub(crate) fn push_approval_record(channel: &BridgeApproval, record: ApprovalLogRecord) {
    if let Some(records) = channel.records.as_ref() {
        records
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(record);
    }
}

/// `planModeRejection`（`runtime.ts:610`）
pub(crate) fn plan_mode_rejection(tool: &str) -> String {
    format!(
        "Tool {tool} blocked: plan mode only allows writing plan documents under plans/. Do not run commands, spawn subagents, or modify other files; finish the plan document and wait for the user to confirm it."
    )
}

/// `runtime.ts:8521` 的只读拒绝文案。
fn read_only_rejection(tool: &str) -> String {
    format!("Tool {tool} blocked: the session is in read-only mode.")
}

/// `job` 工具：`list` / `output` / `wait` / `send` / `resize` / `kill` 的 action 分发在
/// [`execute_job_tool`] 里（与 Node `tools.ts` 同一份文案）。
pub fn run_job_tool(
    jobs: Option<&Arc<dyn JobManager>>,
    call: &ToolCallInput,
    should_abort: &dyn Fn() -> bool,
) -> ToolOutcome {
    let Some(jobs) = jobs else {
        return ToolOutcome::text(NO_JOBS, false);
    };
    let args = parse_arguments(&call.arguments);
    let result = execute_job_tool_with_abort(jobs.as_ref(), &args, should_abort);
    ToolOutcome::text(result.output, result.ok)
}

/// `JSON.parse(arguments)` 的对象形态；非法 / 非对象一律当空入参（`command` 缺失会由执行面
/// 回 `command is empty.`）。
fn parse_arguments(arguments: &str) -> serde_json::Map<String, Value> {
    match serde_json::from_str::<Value>(arguments) {
        Ok(Value::Object(map)) => map,
        _ => serde_json::Map::new(),
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::turn_host::AbortFlag;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "meow-server-tool-exec-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn call(arguments: &str) -> ToolCallInput {
        ToolCallInput {
            id: "call-1".to_owned(),
            name: "run_command".to_owned(),
            arguments: arguments.to_owned(),
        }
    }

    #[test]
    fn empty_command_matches_the_node_receipt() {
        let dir = temp_dir("empty");
        let outcome = run_command_tool(&dir, &call("{}"), AbortFlag::new().handle(), None);
        assert!(!outcome.ok);
        assert_eq!(outcome.output, "command is empty.");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn abort_flag_stops_the_command_before_it_spawns() {
        let dir = temp_dir("abort");
        let abort = AbortFlag::new();
        abort.abort();
        let outcome = run_command_tool(
            &dir,
            &call(r#"{"command":"echo hello"}"#),
            abort.handle(),
            None,
        );
        assert!(!outcome.ok);
        assert_eq!(outcome.output, "Command aborted by the user.");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn background_without_a_job_manager_matches_the_node_receipt() {
        let dir = temp_dir("background");
        let outcome = run_command_tool(
            &dir,
            &call(r#"{"command":"echo hello","background":true}"#),
            AbortFlag::new().handle(),
            None,
        );
        assert!(!outcome.ok);
        assert_eq!(outcome.output, NO_JOBS);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn background_starts_a_job_that_the_job_tool_can_list() {
        let dir = temp_dir("background-job");
        let jobs: Arc<dyn JobManager> = Arc::new(meow_tool_exec::jobs::create_local_job_manager());
        let started = run_command_tool(
            &dir,
            &call(r#"{"command":"echo job-hello","background":true}"#),
            AbortFlag::new().handle(),
            Some(&jobs),
        );
        assert!(started.ok, "{}", started.output);
        assert!(started.output.starts_with("Started background job job-"));

        let listed = run_job_tool(Some(&jobs), &call(r#"{"action":"list"}"#), &|| false);
        assert!(listed.ok);
        assert!(
            listed.output.contains("echo job-hello"),
            "{}",
            listed.output
        );

        let id = started
            .output
            .split_whitespace()
            .nth(3)
            .expect("job id in receipt")
            .trim_end_matches(':')
            .to_owned();
        let waited = run_job_tool(
            Some(&jobs),
            &call(&format!(
                r#"{{"action":"wait","job_id":"{id}","timeout_ms":10000}}"#
            )),
            &|| false,
        );
        assert!(waited.ok, "{}", waited.output);
        assert!(waited.output.contains("job-hello"), "{}", waited.output);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn job_wait_returns_promptly_when_the_turn_is_aborted() {
        let dir = temp_dir("job-wait-abort");
        let jobs: Arc<dyn JobManager> = Arc::new(meow_tool_exec::jobs::create_local_job_manager());
        let started = run_command_tool(
            &dir,
            &call(r#"{"command":"ping -n 6 127.0.0.1","background":true}"#),
            AbortFlag::new().handle(),
            Some(&jobs),
        );
        assert!(started.ok, "{}", started.output);
        let id = started
            .output
            .split_whitespace()
            .nth(3)
            .expect("job id in receipt")
            .trim_end_matches(':')
            .to_owned();
        let aborted = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let signal = aborted.clone();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(150));
            signal.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        let began = std::time::Instant::now();
        let waited = run_job_tool(
            Some(&jobs),
            &call(&format!(
                r#"{{"action":"wait","job_id":"{id}","timeout_ms":30000}}"#
            )),
            &|| aborted.load(std::sync::atomic::Ordering::SeqCst),
        );
        assert!(!waited.ok, "{}", waited.output);
        assert!(
            waited.output.contains("the turn was aborted"),
            "{}",
            waited.output
        );
        assert!(
            began.elapsed() < std::time::Duration::from_secs(2),
            "wait ignored the abort flag for {:?}",
            began.elapsed()
        );
        let _ = jobs.kill(&id);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn run_code_bridges_writes_in_auto_and_stays_read_only_in_read_only() {
        let dir = temp_dir("run-code");
        let args = r#"{"code":"return await meow.write(\"code.txt\", \"hi\");"}"#;
        let mut call = call(args);
        call.name = "run_code".to_owned();

        let written = run_code_tool(&dir, &call, AbortFlag::new().handle(), None, "auto");
        assert!(written.ok, "{}", written.output);
        assert_eq!(
            std::fs::read_to_string(dir.join("code.txt")).expect("bridged write"),
            "hi"
        );

        std::fs::remove_file(dir.join("code.txt")).ok();
        let blocked = run_code_tool(&dir, &call, AbortFlag::new().handle(), None, "read-only");
        assert!(
            blocked
                .output
                .contains("Tool write_file blocked: the session is in read-only mode."),
            "{}",
            blocked.output
        );
        assert!(!dir.join("code.txt").exists());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn plan_mode_only_allows_writes_under_plans_and_rejects_commands() {
        let dir = temp_dir("run-code-plan");
        let mut plan_call =
            call(r#"{"code":"return await meow.write(\"plans/plan.md\", \"steps\");"}"#);
        plan_call.name = "run_code".to_owned();
        let allowed = run_code_tool_in_mode(
            &dir,
            &plan_call,
            AbortFlag::new().handle(),
            None,
            "auto",
            "plan",
        );
        assert!(!allowed.output.contains("blocked"), "{}", allowed.output);
        assert_eq!(
            std::fs::read_to_string(dir.join("plans").join("plan.md")).expect("plan write"),
            "steps"
        );

        let mut other_call = call(r#"{"code":"return await meow.write(\"code.txt\", \"hi\");"}"#);
        other_call.name = "run_code".to_owned();
        let rejected = run_code_tool_in_mode(
            &dir,
            &other_call,
            AbortFlag::new().handle(),
            None,
            "auto",
            "plan",
        );
        assert!(
            rejected
                .output
                .contains("plan mode only allows writing plan documents under plans/"),
            "{}",
            rejected.output
        );
        assert!(!dir.join("code.txt").exists());

        let mut command_call = call(r#"{"code":"return await meow.run(\"echo hi\");"}"#);
        command_call.name = "run_code".to_owned();
        let command = run_code_tool_in_mode(
            &dir,
            &command_call,
            AbortFlag::new().handle(),
            None,
            "full",
            "plan",
        );
        assert!(
            command
                .output
                .contains("Tool run_command blocked: plan mode"),
            "{}",
            command.output
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn run_code_reads_files_inside_the_sandbox() {
        let dir = temp_dir("run-code-read");
        std::fs::write(dir.join("note.txt"), "sandbox").expect("seed");
        let mut call = call(r#"{"code":"return await meow.read(\"note.txt\");"}"#);
        call.name = "run_code".to_owned();
        // `ask` 档不桥接写/命令，但读在沙箱内实现，照样能跑
        let outcome = run_code_tool(&dir, &call, AbortFlag::new().handle(), None, "ask");
        assert!(outcome.ok, "{}", outcome.output);
        assert!(outcome.output.contains("sandbox"), "{}", outcome.output);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn job_tool_without_a_manager_matches_the_node_receipt() {
        let outcome = run_job_tool(None, &call(r#"{"action":"list"}"#), &|| false);
        assert!(!outcome.ok);
        assert_eq!(outcome.output, NO_JOBS);
    }
}

#[cfg(test)]
mod approval_tests {
    use std::sync::Mutex;

    use super::*;
    use crate::turn_host::AbortFlag;
    use meow_core::approval::ApprovalDecision;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "meow-server-tool-exec-approval-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn write_call() -> ToolCallInput {
        ToolCallInput {
            id: "call-1".to_owned(),
            name: "run_code".to_owned(),
            arguments: r#"{"code":"return await meow.write(\"code.txt\", \"hi\");"}"#.to_owned(),
        }
    }

    fn channel(events: &Arc<Mutex<Vec<Value>>>, decision: ApprovalDecision) -> BridgeApproval {
        let sink = Arc::clone(events);
        BridgeApproval {
            session_id: "s1".to_owned(),
            parent_call_id: "call-1".to_owned(),
            decider: Arc::new(move |_| decision.clone()),
            emitter: Arc::new(move |value: &Value| sink.lock().unwrap().push(value.clone())),
            records: None,
            diagnostics: None,
            meta: Default::default(),
        }
    }

    #[test]
    fn ask_mode_bridges_a_write_only_after_approval() {
        let dir = temp_dir("ask");
        let events: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let denied = channel(
            &events,
            ApprovalDecision::Denied {
                feedback: Some("nope".to_owned()),
            },
        );
        let outcome = run_code_tool_with_approval(
            &dir,
            &write_call(),
            AbortFlag::new().handle(),
            None,
            "ask",
            "chat",
            Some(&denied),
        );
        assert!(
            outcome
                .output
                .contains("User denied this tool call. Reason: nope"),
            "{}",
            outcome.output
        );
        assert!(!dir.join("code.txt").exists(), "被拒的写不能落盘");

        let frames = events.lock().unwrap();
        assert_eq!(frames.len(), 2, "{frames:?}");
        assert_eq!(frames[0]["type"], "approval_required");
        assert_eq!(frames[0]["callId"], "call-1:host:1");
        assert_eq!(frames[1]["type"], "approval_resolved");
        drop(frames);

        let allowed = channel(&events, ApprovalDecision::Approved);
        let outcome = run_code_tool_with_approval(
            &dir,
            &write_call(),
            AbortFlag::new().handle(),
            None,
            "ask",
            "chat",
            Some(&allowed),
        );
        assert!(!outcome.output.contains("denied"), "{}", outcome.output);
        assert_eq!(
            std::fs::read_to_string(dir.join("code.txt")).expect("批准的写应落盘"),
            "hi"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn verifier_host_file_writes_are_blocked_but_commands_remain_bridgeable() {
        let dir = temp_dir("deny-host-writes");
        let outcome = run_code_tool_with_approval_policy(
            &dir,
            &write_call(),
            AbortFlag::new().handle(),
            None,
            "full",
            "chat",
            None,
            true,
        );
        assert!(!outcome.output.is_empty());
        assert!(
            outcome
                .output
                .contains("this agent role may run checks but must not modify files"),
            "{}",
            outcome.output
        );
        assert!(
            !dir.join("code.txt").exists(),
            "验证角色不能经 run_code 写文件"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn auto_mode_asks_only_when_the_target_is_not_auto_approvable() {
        let dir = temp_dir("auto");
        let events: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        // 工作区内的写：auto 直接放行，不发审批事件
        let channel_ok = channel(&events, ApprovalDecision::Approved);
        let outcome = run_code_tool_with_approval(
            &dir,
            &write_call(),
            AbortFlag::new().handle(),
            None,
            "auto",
            "chat",
            Some(&channel_ok),
        );
        assert!(!outcome.output.contains("denied"), "{}", outcome.output);
        assert!(events.lock().unwrap().is_empty(), "auto 可放行时不该发审批");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn without_a_channel_ask_stays_unbridged_and_auto_keeps_legacy_behaviour() {
        let dir = temp_dir("no-channel");
        let ask = run_code_tool_with_approval(
            &dir,
            &write_call(),
            AbortFlag::new().handle(),
            None,
            "ask",
            "chat",
            None,
        );
        assert!(
            ask.output
                .contains("host write/command tools are unavailable"),
            "{}",
            ask.output
        );
        assert!(!dir.join("code.txt").exists());

        let auto = run_code_tool_with_approval(
            &dir,
            &write_call(),
            AbortFlag::new().handle(),
            None,
            "auto",
            "chat",
            None,
        );
        assert!(!auto.output.contains("blocked"), "{}", auto.output);
        assert_eq!(
            std::fs::read_to_string(dir.join("code.txt")).expect("auto 维持既有行为"),
            "hi"
        );
        std::fs::remove_dir_all(&dir).ok();
    }
}

#[cfg(test)]
mod policy_tests {
    use std::sync::Mutex;

    use super::*;
    use crate::turn_host::AbortFlag;
    use meow_core::approval::ApprovalDecision;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "meow-server-tool-exec-policy-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn run_call() -> ToolCallInput {
        ToolCallInput {
            id: "call-1".to_owned(),
            name: "run_code".to_owned(),
            arguments: r#"{"code":"return await meow.run(\"echo hi\");"}"#.to_owned(),
        }
    }

    fn write_policy(dir: &Path, rules: &str) {
        std::fs::create_dir_all(dir.join(".meowcode")).unwrap();
        std::fs::write(dir.join(".meowcode").join("policy.json"), rules).unwrap();
    }

    fn channel(events: &Arc<Mutex<Vec<Value>>>) -> BridgeApproval {
        let sink = Arc::clone(events);
        BridgeApproval {
            session_id: "s1".to_owned(),
            parent_call_id: "call-1".to_owned(),
            decider: Arc::new(|_| ApprovalDecision::Approved),
            emitter: Arc::new(move |value: &Value| sink.lock().unwrap().push(value.clone())),
            records: None,
            diagnostics: None,
            meta: Default::default(),
        }
    }

    #[test]
    fn policy_deny_rejects_before_approval_and_allow_skips_it() {
        let dir = temp_dir("deny");
        write_policy(
            &dir,
            r#"{"version":1,"rules":[{"id":"no-echo","action":"deny","match":{"kind":"command-prefix","value":"echo"},"reason":"blocked in tests"}]}"#,
        );
        let events: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let denied = run_code_tool_with_approval(
            &dir,
            &run_call(),
            AbortFlag::new().handle(),
            None,
            "ask",
            "chat",
            Some(&channel(&events)),
        );
        // 回执被 run_code 包成 JSON（内层引号被转义），按不含引号的片段断言
        assert!(
            denied
                .output
                .contains("Tool run_command rejected by project policy")
                && denied.output.contains("no-echo")
                && denied.output.contains("blocked in tests"),
            "{}",
            denied.output
        );
        assert!(events.lock().unwrap().is_empty(), "policy deny 不该发审批");

        write_policy(
            &dir,
            r#"{"version":1,"rules":[{"id":"ok-echo","action":"allow","match":{"kind":"command-prefix","value":"echo"}}]}"#,
        );
        let allowed = run_code_tool_with_approval(
            &dir,
            &run_call(),
            AbortFlag::new().handle(),
            None,
            "ask",
            "chat",
            Some(&channel(&events)),
        );
        assert!(!allowed.output.contains("rejected"), "{}", allowed.output);
        assert!(events.lock().unwrap().is_empty(), "policy allow 不该发审批");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn policy_ask_forces_approval_even_in_full_mode() {
        let dir = temp_dir("ask");
        write_policy(
            &dir,
            r#"{"version":1,"rules":[{"id":"ask-echo","action":"ask","match":{"kind":"command-prefix","value":"echo"}}]}"#,
        );
        let events: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let outcome = run_code_tool_with_approval(
            &dir,
            &run_call(),
            AbortFlag::new().handle(),
            None,
            "full",
            "chat",
            Some(&channel(&events)),
        );
        let frames = events.lock().unwrap();
        assert_eq!(frames.len(), 2, "{frames:?}");
        assert_eq!(frames[0]["type"], "approval_required");
        drop(frames);
        assert!(!outcome.output.contains("rejected"), "{}", outcome.output);
        std::fs::remove_dir_all(&dir).ok();
    }
}

#[cfg(test)]
mod remembered_tests {
    use std::sync::Mutex;

    use super::*;
    use crate::turn_host::AbortFlag;
    use meow_core::approval::ApprovalDecision;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "meow-server-tool-exec-remembered-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".meowcode")).expect("create temp dir");
        dir
    }

    fn run_call(command: &str) -> ToolCallInput {
        ToolCallInput {
            id: "call-1".to_owned(),
            name: "run_code".to_owned(),
            arguments: format!(r#"{{"code":"return await meow.run(\"{command}\");"}}"#),
        }
    }

    fn channel(events: &Arc<Mutex<Vec<Value>>>) -> BridgeApproval {
        let sink = Arc::clone(events);
        BridgeApproval {
            session_id: "s1".to_owned(),
            parent_call_id: "call-1".to_owned(),
            decider: Arc::new(|_| ApprovalDecision::Denied { feedback: None }),
            emitter: Arc::new(move |value: &Value| sink.lock().unwrap().push(value.clone())),
            records: None,
            diagnostics: None,
            meta: Default::default(),
        }
    }

    #[test]
    fn a_remembered_command_rule_skips_the_approval() {
        let dir = temp_dir("command");
        std::fs::write(
            dir.join(".meowcode").join("approvals.json"),
            r#"{"version":1,"rules":[{"id":"echo-ok","tool":"run_command","match":{"kind":"command-prefix","value":"echo"},"createdAt":"2026-01-01T00:00:00.000Z"}]}"#,
        )
        .unwrap();
        let events: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let outcome = run_code_tool_with_approval(
            &dir,
            &run_call("echo hum"),
            AbortFlag::new().handle(),
            None,
            "ask",
            "chat",
            Some(&channel(&events)),
        );
        assert!(
            !outcome.output.contains("denied"),
            "已记住的规则应免审批：{}",
            outcome.output
        );
        assert!(
            events.lock().unwrap().is_empty(),
            "{:?}",
            events.lock().unwrap()
        );

        // 规则不覆盖的命令仍要审批（这里 decider 拒绝）
        let missing = run_code_tool_with_approval(
            &dir,
            &run_call("echo other && whoami"),
            AbortFlag::new().handle(),
            None,
            "ask",
            "chat",
            Some(&channel(&events)),
        );
        assert!(
            missing.output.contains("User denied this tool call"),
            "{}",
            missing.output
        );
        assert_eq!(events.lock().unwrap().len(), 2);
        std::fs::remove_dir_all(&dir).ok();
    }
}

#[cfg(test)]
mod records_tests {
    use std::sync::Mutex;

    use super::*;
    use crate::turn_host::AbortFlag;
    use meow_core::approval::ApprovalDecision;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "meow-server-tool-exec-records-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".meowcode")).expect("create temp dir");
        dir
    }

    fn write_call() -> ToolCallInput {
        ToolCallInput {
            id: "call-1".to_owned(),
            name: "run_code".to_owned(),
            arguments: r#"{"code":"return await meow.write(\"out.txt\", \"hi\");"}"#.to_owned(),
        }
    }

    fn channel(
        records: &Arc<Mutex<Vec<ApprovalLogRecord>>>,
        decision: ApprovalDecision,
    ) -> BridgeApproval {
        let sink = Arc::clone(records);
        BridgeApproval {
            session_id: "s1".to_owned(),
            parent_call_id: "call-1".to_owned(),
            decider: Arc::new(move |_| decision.clone()),
            emitter: Arc::new(|_: &Value| {}),
            records: Some(sink),
            diagnostics: None,
            meta: Default::default(),
        }
    }

    /// `awaitApproval` + `appendApproval` 的成对记录：requested 在前、approved 在后，
    /// `callId` 与事件同一个（`<parent>:host:<seq>`）。
    #[test]
    fn an_approved_ask_records_requested_then_resolved() {
        let dir = temp_dir("ask-approved");
        let records: Arc<Mutex<Vec<ApprovalLogRecord>>> = Arc::new(Mutex::new(Vec::new()));
        let outcome = run_code_tool_with_approval(
            &dir,
            &write_call(),
            AbortFlag::new().handle(),
            None,
            "ask",
            "chat",
            Some(&channel(&records, ApprovalDecision::Approved)),
        );
        assert!(!outcome.output.contains("denied"), "{}", outcome.output);
        let input = serde_json::json!({"path": "out.txt", "content": "hi"});
        let drained = records.lock().unwrap().clone();
        assert_eq!(drained.len(), 2, "{drained:?}");
        assert!(
            matches!(
                &drained[0],
                ApprovalLogRecord::Requested { call_id, tool, input: recorded, diff, .. }
                    if call_id == "call-1:host:1" && tool == "write_file" && recorded == &input
                        && diff.is_some()
            ),
            "{drained:?}"
        );
        assert_eq!(
            drained[1],
            ApprovalLogRecord::Resolved {
                call_id: "call-1:host:1".to_owned(),
                tool: "write_file".to_owned(),
                input,
                approved: true,
                reason: None,
            }
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 拒绝同样回写：`approved = false`，且没有 `reason`（普通 ask 分支）。
    #[test]
    fn a_denied_ask_records_a_false_resolution() {
        let dir = temp_dir("ask-denied");
        let records: Arc<Mutex<Vec<ApprovalLogRecord>>> = Arc::new(Mutex::new(Vec::new()));
        let outcome = run_code_tool_with_approval(
            &dir,
            &write_call(),
            AbortFlag::new().handle(),
            None,
            "ask",
            "chat",
            Some(&channel(
                &records,
                ApprovalDecision::Denied { feedback: None },
            )),
        );
        assert!(
            outcome.output.contains("User denied this tool call"),
            "{}",
            outcome.output
        );
        let drained = records.lock().unwrap().clone();
        assert_eq!(drained.len(), 2, "{drained:?}");
        assert!(
            matches!(
                &drained[1],
                ApprovalLogRecord::Resolved {
                    approved: false,
                    reason: None,
                    ..
                }
            ),
            "{drained:?}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 免审批分支（auto / 工作区内写）只落一条 `approval`，`reason` 是 auto 的原因。
    #[test]
    fn an_auto_approved_write_records_the_reason_without_requested() {
        let dir = temp_dir("auto");
        let records: Arc<Mutex<Vec<ApprovalLogRecord>>> = Arc::new(Mutex::new(Vec::new()));
        let outcome = run_code_tool_with_approval(
            &dir,
            &write_call(),
            AbortFlag::new().handle(),
            None,
            "auto",
            "chat",
            Some(&channel(&records, ApprovalDecision::Approved)),
        );
        assert!(outcome.ok, "{}", outcome.output);
        let drained = records.lock().unwrap().clone();
        assert_eq!(
            drained,
            vec![ApprovalLogRecord::Resolved {
                call_id: "call-1:host:1".to_owned(),
                tool: "write_file".to_owned(),
                input: serde_json::json!({"path": "out.txt", "content": "hi"}),
                approved: true,
                reason: Some("writable_root".to_owned()),
            }]
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 已记住的规则命中时 `reason: "rule"`。
    #[test]
    fn a_remembered_rule_records_the_rule_reason() {
        let dir = temp_dir("remembered");
        std::fs::write(
            dir.join(".meowcode").join("approvals.json"),
            r#"{"version":1,"rules":[{"id":"echo-ok","tool":"run_command","match":{"kind":"command-prefix","value":"echo"},"createdAt":"2026-01-01T00:00:00.000Z"}]}"#,
        )
        .unwrap();
        let records: Arc<Mutex<Vec<ApprovalLogRecord>>> = Arc::new(Mutex::new(Vec::new()));
        let mut call = write_call();
        call.arguments = r#"{"code":"return await meow.run(\"echo hum\");"}"#.to_owned();
        let outcome = run_code_tool_with_approval(
            &dir,
            &call,
            AbortFlag::new().handle(),
            None,
            "ask",
            "chat",
            Some(&channel(
                &records,
                ApprovalDecision::Denied { feedback: None },
            )),
        );
        assert!(!outcome.output.contains("denied"), "{}", outcome.output);
        let drained = records.lock().unwrap().clone();
        assert_eq!(drained.len(), 1, "{drained:?}");
        assert!(
            matches!(
                &drained[0],
                ApprovalLogRecord::Resolved { approved: true, reason: Some(reason), .. }
                    if reason == "rule"
            ),
            "{drained:?}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// policy ask 强制审批：批准时 `reason: "policy"`（`runtime.ts:8583`）。
    #[test]
    fn a_policy_ask_records_the_policy_reason() {
        let dir = temp_dir("policy-ask");
        std::fs::write(
            dir.join(".meowcode").join("policy.json"),
            r#"{"version":1,"rules":[{"id":"ask-echo","action":"ask","match":{"kind":"command-prefix","value":"echo"}}]}"#,
        )
        .unwrap();
        let records: Arc<Mutex<Vec<ApprovalLogRecord>>> = Arc::new(Mutex::new(Vec::new()));
        let mut call = write_call();
        call.arguments = r#"{"code":"return await meow.run(\"echo hi\");"}"#.to_owned();
        run_code_tool_with_approval(
            &dir,
            &call,
            AbortFlag::new().handle(),
            None,
            "full",
            "chat",
            Some(&channel(&records, ApprovalDecision::Approved)),
        );
        let drained = records.lock().unwrap().clone();
        assert_eq!(drained.len(), 2, "{drained:?}");
        assert!(
            matches!(
                &drained[1],
                ApprovalLogRecord::Resolved { approved: true, reason: Some(reason), .. }
                    if reason == "policy"
            ),
            "{drained:?}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 计划模式的 plans/ 写入不落审批条目（Node 的 `planPaths !== null` 短路）。
    #[test]
    fn plan_mode_writes_do_not_record_approvals() {
        let dir = temp_dir("plan");
        let records: Arc<Mutex<Vec<ApprovalLogRecord>>> = Arc::new(Mutex::new(Vec::new()));
        let mut call = write_call();
        call.arguments =
            r#"{"code":"return await meow.write(\"plans/plan.md\", \"steps\");"}"#.to_owned();
        let outcome = run_code_tool_with_approval(
            &dir,
            &call,
            AbortFlag::new().handle(),
            None,
            "auto",
            "plan",
            Some(&channel(&records, ApprovalDecision::Approved)),
        );
        assert!(!outcome.output.contains("blocked"), "{}", outcome.output);
        assert!(records.lock().unwrap().is_empty());
        std::fs::remove_dir_all(&dir).ok();
    }
}
