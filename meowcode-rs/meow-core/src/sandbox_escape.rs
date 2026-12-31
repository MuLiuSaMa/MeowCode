//! `runtime.ts` 的 `runToolWithSandboxEscape` / `awaitSandboxEscape`：沙箱拒绝 → **一次**审批 →
//! 沙箱外重试。
//!
//! Node 刻意把这条路放在普通工具审批之外（`awaitSandboxEscape` 不走 PermissionRequest hook：
//! hook 能放行工具，但不能替用户决定「出沙箱」）：
//!
//! - 只重试一次，不递归；`unknown_denied`（裸 `permission denied` 且命令 / 输出里没有写删上下文）
//!   不问，直接把首次结果回给模型。
//! - 审批单独登记成 `${call.id}:outside`，载荷 `sandboxEscape: { command, detail }` 让 UI
//!   知道这次不是「放行普通工具」，而是「把这条命令挪出沙箱再跑一次」。
//! - 会话落两条：`approval_requested`（弹窗前写、写完 flush）与 `approval`（`reason` 是
//!   `sandbox_denied` 或 `sandbox_escape`；批准时 `approved` 取**重跑**的 ok）。
//! - 批准后回执最前面加一行 `[sandbox]`；不批时首次结果原样返回（那条
//!   `The command was blocked by the write sandbox.` 已经由 `run_command` 拼好）。
//!
//! 判定、组装、结算都是纯函数；[`run_escape_flow`] 只负责「跑 → 问 → 再跑 → 落账」的顺序，
//! 所有副作用从 [`EscapeEffects`] 进来，三种结局（不逃逸 / 批准 / 不批）都能用内存实现单测。
//! 生产实现是 `SessionEscape`：审批走 [`TurnHost::approve`]，落账走 [`SessionLog`]。

use serde_json::Value;

use crate::approval::{ApprovalDecision, ApprovalRequest};
use crate::session_log::SessionLog;
use crate::tools::ToolOutcome;
use crate::turn::TurnHost;
use meow_events::{ApprovalRequired, EventPayload, MeowEvent, SandboxEscape};
use meow_sandbox::types::{SandboxDenial, SandboxDenialKind};
use meow_session::SessionError;
use meow_session::json::{JsObject, JsValue};

/// `[sandbox] The first attempt was blocked; retried without the sandbox after user approval.`
pub const RETRY_NOTE: &str =
    "[sandbox] The first attempt was blocked; retried without the sandbox after user approval.";

/// `${call.id}:outside`：审批表里的独立一行，不和原调用共用 callId（用户可能只批出沙箱这一半）。
pub fn escape_call_id(call_id: &str) -> String {
    format!("{call_id}:outside")
}

/// 首跑结果值不值得问一次「出沙箱重试」。
///
/// `unknown_denied` 是弱信号：裸 `permission denied`（git / ssh 常见）没带写删上下文时
/// 分不清是沙箱拦的还是工具自己权限不够，弹窗只会让人困惑。
pub fn escape_denial(first: &ToolOutcome) -> Option<&SandboxDenial> {
    first
        .sandbox_denial
        .as_ref()
        .filter(|denial| denial.kind != SandboxDenialKind::UnknownDenied)
}

/// 一次「出沙箱重试」要问什么、给 UI 看什么。
#[derive(Debug, Clone, Copy)]
pub struct EscapeContext<'a> {
    pub session_id: &'a str,
    /// `session.cwd`：审批窗上标「在哪个工作区出沙箱」。
    pub workspace: Option<&'a str>,
    /// `null` = 不在回合里（例如单测 / 恢复路径），此时不写 `approval_requested`。
    pub turn_id: Option<&'a str>,
    pub call_id: &'a str,
    pub tool: &'a str,
    pub input: &'a Value,
}

/// 审批要用的整份计划：登记用的 id、`TurnHost::approve` 的请求、UI 的逃逸载荷。
#[derive(Debug, Clone, PartialEq)]
pub struct EscapePlan {
    pub call_id: String,
    pub request: ApprovalRequest,
    pub escape: SandboxEscape,
}

/// 结算原因（`SessionEntry` 里 `approval.reason` 的两个取值）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EscapeReason {
    SandboxDenied,
    SandboxEscape,
}

impl EscapeReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SandboxDenied => "sandbox_denied",
            Self::SandboxEscape => "sandbox_escape",
        }
    }
}

/// 一次逃逸的结局：落账口径 + 回给模型的回执。
#[derive(Debug, Clone)]
pub struct Settlement {
    pub approved: bool,
    pub reason: EscapeReason,
    pub result: ToolOutcome,
}

/// 组装审批计划。`None` = 不用问（没被拦，或只是 `unknown_denied`）。
pub fn plan(context: &EscapeContext<'_>, first: &ToolOutcome) -> Option<EscapePlan> {
    let denial = escape_denial(first)?;
    let call_id = escape_call_id(context.call_id);
    let escape = SandboxEscape {
        command: command_text(context.input),
        detail: denial.evidence.clone(),
    };
    Some(EscapePlan {
        request: ApprovalRequest {
            call_id: call_id.clone(),
            session_id: context.session_id.to_owned(),
            workspace: context.workspace.map(str::to_owned),
            tool: context.tool.to_owned(),
            input: context.input.clone(),
            diff: None,
            risk: None,
            stale: false,
            hook_reason: None,
            sandbox_escape: Some(escape.clone()),
            parent_session_id: None,
            agent_id: None,
            agent_description: None,
        },
        call_id,
        escape,
    })
}

/// `retried: None` = 用户没批（或回合已中止）。批准时回执带 `[sandbox]` 前缀，
/// `spilled` / `sandboxDenial` 沿用重跑结果（Node 是 `{...retried, output: 前缀 + …}`）。
pub fn settle(first: ToolOutcome, retried: Option<ToolOutcome>) -> Settlement {
    match retried {
        Some(retried) => Settlement {
            approved: true,
            reason: EscapeReason::SandboxEscape,
            result: ToolOutcome {
                output: format!("{RETRY_NOTE}\n{}", retried.output),
                ..retried
            },
        },
        None => Settlement {
            approved: false,
            reason: EscapeReason::SandboxDenied,
            result: first,
        },
    }
}

/// `appendApprovalRequested({ turnId, callId, tool, input, sandboxEscape })` 的条目体。
pub fn requested_entry(context: &EscapeContext<'_>, plan: &EscapePlan) -> JsObject {
    let mut object = JsObject::new();
    if let Some(turn_id) = context.turn_id {
        object.set("turnId", JsValue::from(turn_id));
    }
    object.set("callId", JsValue::from(plan.call_id.as_str()));
    object.set("tool", JsValue::from(context.tool));
    object.set("input", input_value(context.input));
    object.set("sandboxEscape", escape_value(&plan.escape));
    object
}

/// `appendApproval(…, { turnId?, reason })` 的 options 体：store 按真值决定写不写这两个键。
pub fn settlement_options(context: &EscapeContext<'_>, settlement: &Settlement) -> JsObject {
    let mut options = JsObject::new();
    if let Some(turn_id) = context.turn_id {
        options.set("turnId", JsValue::from(turn_id));
    }
    options.set("reason", JsValue::from(settlement.reason.as_str()));
    options
}

/// 逃逸流程碰到的全部副作用。
///
/// 生产实现是 `SessionEscape`；单测用内存实现即可断言「问没问、跑了几趟、落了什么账」。
pub trait EscapeEffects {
    /// Node 在登记审批**之前**查一次 `turnAbort`：已中止就不再弹窗，按「不批」结算。
    fn aborted(&mut self) -> bool;
    /// 写 `approval_requested`（Node 只在有 turnId 时写，写完立刻 flush）。
    fn record_requested(
        &mut self,
        context: &EscapeContext<'_>,
        plan: &EscapePlan,
    ) -> Result<(), SessionError>;
    /// 弹一次审批并等结果；实现方负责 emit `approval_required` / `approval_resolved`。
    fn ask(&mut self, context: &EscapeContext<'_>, plan: &EscapePlan) -> bool;
    /// 写 `approval` 条目（带 `reason`）。
    fn record_settled(
        &mut self,
        context: &EscapeContext<'_>,
        plan: &EscapePlan,
        settlement: &Settlement,
    ) -> Result<(), SessionError>;
}

/// 首跑 `enforce` → 判定 → 审批 → 批准则 `bypass` 重跑 → 结算落账。
///
/// 重试只有一次：这里没有循环，`bypass` 那一趟即使再被拦也只能原样回给模型。
pub fn run_escape_flow<E, R>(
    effects: &mut E,
    context: &EscapeContext<'_>,
    mut run: R,
) -> Result<ToolOutcome, SessionError>
where
    E: EscapeEffects,
    R: FnMut(bool) -> ToolOutcome,
{
    let first = run(false);
    let Some(plan) = plan(context, &first) else {
        return Ok(first);
    };
    effects.record_requested(context, &plan)?;
    let approved = if effects.aborted() {
        false
    } else {
        effects.ask(context, &plan)
    };
    let retried = approved.then(|| run(true));
    let settlement = settle(first, retried);
    effects.record_settled(context, &plan, &settlement)?;
    Ok(settlement.result)
}

/// 生产接线：宿主问审批，会话落账。`turn.rs` 在 `runner.execute(call)` 那一处分派过来。
pub fn run_with_escape<H, R>(
    host: &mut H,
    log: &mut SessionLog<'_>,
    context: &EscapeContext<'_>,
    run: R,
) -> Result<ToolOutcome, SessionError>
where
    H: TurnHost + ?Sized,
    R: FnMut(bool) -> ToolOutcome,
{
    run_escape_flow(&mut SessionEscape { host, log }, context, run)
}

struct SessionEscape<'a, 'log, H: ?Sized> {
    host: &'a mut H,
    log: &'a mut SessionLog<'log>,
}

impl<H: TurnHost + ?Sized> EscapeEffects for SessionEscape<'_, '_, H> {
    fn aborted(&mut self) -> bool {
        self.host.aborted()
    }

    fn record_requested(
        &mut self,
        context: &EscapeContext<'_>,
        plan: &EscapePlan,
    ) -> Result<(), SessionError> {
        if context.turn_id.is_none() {
            return Ok(());
        }
        // 直接走 store：`SessionLog::approval_requested` 没有 `sandboxEscape` 参数，
        // 而这一条正是弹窗和重启恢复的唯一凭据（多一个键就少一次「这条审批在问什么」）。
        self.log
            .store_mut()
            .append_approval_requested(&JsValue::object(requested_entry(context, plan)))?;
        self.log.flush()
    }

    fn ask(&mut self, context: &EscapeContext<'_>, plan: &EscapePlan) -> bool {
        self.host.emit(required_event(context, plan));
        let decision: ApprovalDecision = self.host.approve(&plan.request);
        let by = if !decision.is_approved() && self.host.aborted() {
            meow_events::ApprovalBy::Abort
        } else {
            meow_events::ApprovalBy::User
        };
        self.host.emit(crate::approval::approval_resolved_event_by(
            context.session_id,
            &plan.call_id,
            &decision,
            by,
        ));
        decision.is_approved()
    }

    fn record_settled(
        &mut self,
        context: &EscapeContext<'_>,
        plan: &EscapePlan,
        settlement: &Settlement,
    ) -> Result<(), SessionError> {
        // 同样走 store：`SessionLog::approval` 没有 `reason`，缺了它就无法区分
        // 「用户不要这条命令」和「用户不要出沙箱」。
        self.log.store_mut().append_approval(
            plan.call_id.clone(),
            context.tool.to_owned(),
            &input_value(context.input),
            settlement.approved,
            &JsValue::object(settlement_options(context, settlement)),
        )?;
        Ok(())
    }
}

/// 与 core 的 `approval_required` 同形，只多一个 `sandboxEscape`：core 那版固定写 `None`，
/// 弹窗就分不清普通工具审批和出沙箱审批。
fn required_event(context: &EscapeContext<'_>, plan: &EscapePlan) -> MeowEvent {
    MeowEvent::new(EventPayload::ApprovalRequired(ApprovalRequired {
        call_id: plan.call_id.clone(),
        session_id: context.session_id.to_owned(),
        workspace: context.workspace.map(str::to_owned),
        parent_session_id: None,
        agent_id: None,
        agent_description: None,
        tool: context.tool.to_owned(),
        input: meow_events::JsValue::from(context.input.clone()),
        diff: None,
        risk: None,
        stale: None,
        kind: None,
        command: None,
        hook_event: None,
        matcher: None,
        source: None,
        hook_reason: None,
        sandbox_escape: Some(plan.escape.clone()),
    }))
}

fn escape_value(escape: &SandboxEscape) -> JsValue {
    let mut object = JsObject::new();
    object.set("command", JsValue::from(escape.command.as_str()));
    object.set("detail", JsValue::from(escape.detail.as_str()));
    JsValue::object(object)
}

fn input_value(input: &Value) -> JsValue {
    JsValue::parse(&input.to_string()).unwrap_or(JsValue::Null)
}

/// `String(input?.command ?? "")`：`run_command` 的 command 正常是字符串。
fn command_text(input: &Value) -> String {
    match input.get("command") {
        None | Some(Value::Null) => String::new(),
        Some(value) => js_string(value),
    }
}

/// `String(value)`：非字符串入参按 JS 的 ToString 兜底，弹窗上别出现 `null`。
fn js_string(value: &Value) -> String {
    match value {
        Value::Null => "null".to_owned(),
        Value::Bool(flag) => flag.to_string(),
        Value::Number(number) => number
            .as_f64()
            .map_or_else(|| number.to_string(), meow_context::js::number_to_string),
        Value::String(text) => text.clone(),
        // `Array.prototype.join` 把 null / undefined 写成空串
        Value::Array(items) => items
            .iter()
            .map(|item| match item {
                Value::Null => String::new(),
                other => js_string(other),
            })
            .collect::<Vec<_>>()
            .join(","),
        Value::Object(_) => "[object Object]".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn denied(kind: SandboxDenialKind) -> ToolOutcome {
        ToolOutcome {
            output: "Set-Content : Access is denied.\n[sandbox] The command was blocked by the write sandbox."
                .to_owned(),
            ok: false,
            images: Vec::new(),
            documents: Vec::new(),
            videos: Vec::new(),
            sandbox_denial: Some(SandboxDenial {
                kind,
                evidence: "Set-Content : Access is denied.".to_owned(),
                exit_code: Some(1),
                writable_roots: Vec::new(),
                evidence_utf16: Vec::new(),
            }),
        }
    }

    fn sample_context<'a>(input: &'a Value) -> EscapeContext<'a> {
        EscapeContext {
            session_id: "session-1",
            workspace: Some("C:/ws"),
            turn_id: Some("turn-1"),
            call_id: "call1",
            tool: "run_command",
            input,
        }
    }

    #[derive(Default)]
    struct FakeEffects {
        aborted: bool,
        approve: bool,
        asked: Vec<String>,
        recorded: Vec<String>,
    }

    impl EscapeEffects for FakeEffects {
        fn aborted(&mut self) -> bool {
            self.aborted
        }

        fn record_requested(
            &mut self,
            _context: &EscapeContext<'_>,
            plan: &EscapePlan,
        ) -> Result<(), SessionError> {
            self.recorded.push(format!("requested:{}", plan.call_id));
            Ok(())
        }

        fn ask(&mut self, _context: &EscapeContext<'_>, plan: &EscapePlan) -> bool {
            self.asked.push(plan.call_id.clone());
            self.approve
        }

        fn record_settled(
            &mut self,
            _context: &EscapeContext<'_>,
            _plan: &EscapePlan,
            settlement: &Settlement,
        ) -> Result<(), SessionError> {
            self.recorded.push(format!(
                "settled:{}:{}",
                settlement.reason.as_str(),
                if settlement.approved {
                    "approved"
                } else {
                    "denied"
                }
            ));
            Ok(())
        }
    }

    #[test]
    fn a_first_run_without_a_denial_is_never_retried() {
        let input = json!({ "command": "echo hi" });
        let context = sample_context(&input);
        let mut effects = FakeEffects {
            approve: true,
            ..FakeEffects::default()
        };
        let mut sandboxes = Vec::new();
        let result = run_escape_flow(&mut effects, &context, |sandbox| {
            sandboxes.push(sandbox);
            ToolOutcome::text_ok("hi\n".to_owned())
        })
        .expect("落账不失败");

        assert_eq!(sandboxes, vec![false]);
        assert!(effects.asked.is_empty());
        assert!(effects.recorded.is_empty());
        assert_eq!(result.output, "hi\n");
    }

    #[test]
    fn an_unknown_denial_is_not_worth_an_escape() {
        let input = json!({ "command": "git status" });
        let context = sample_context(&input);
        let mut effects = FakeEffects {
            approve: true,
            ..FakeEffects::default()
        };
        let first = denied(SandboxDenialKind::UnknownDenied);
        let expected = first.output.clone();
        let mut runs = 0;
        let result = run_escape_flow(&mut effects, &context, |_| {
            runs += 1;
            first.clone()
        })
        .expect("落账不失败");

        assert_eq!(runs, 1);
        assert!(effects.asked.is_empty());
        assert_eq!(result.output, expected);
        assert!(!result.ok);
    }

    #[test]
    fn an_approved_escape_returns_the_bypass_result_behind_the_note() {
        let input = json!({ "command": "Set-Content out.txt hello" });
        let context = sample_context(&input);
        let mut effects = FakeEffects {
            approve: true,
            ..FakeEffects::default()
        };
        let mut sandboxes = Vec::new();
        let result = run_escape_flow(&mut effects, &context, |sandbox| {
            sandboxes.push(sandbox);
            match sandbox {
                false => denied(SandboxDenialKind::WriteDenied),
                true => ToolOutcome::text_ok("bypass-ok".to_owned()),
            }
        })
        .expect("落账不失败");

        assert_eq!(sandboxes, vec![false, true]);
        assert_eq!(effects.asked, vec!["call1:outside".to_owned()]);
        assert_eq!(result.output, format!("{RETRY_NOTE}\nbypass-ok"));
        assert!(result.ok);
        assert_eq!(
            effects.recorded,
            vec![
                "requested:call1:outside".to_owned(),
                "settled:sandbox_escape:approved".to_owned(),
            ]
        );
    }

    #[test]
    fn a_denied_escape_returns_the_first_result_untouched() {
        let input = json!({ "command": "Set-Content out.txt hello" });
        let context = sample_context(&input);
        let mut effects = FakeEffects {
            approve: false,
            ..FakeEffects::default()
        };
        let first = denied(SandboxDenialKind::WriteDenied);
        let expected = first.output.clone();
        let mut runs = 0;
        let result = run_escape_flow(&mut effects, &context, |_| {
            runs += 1;
            first.clone()
        })
        .expect("落账不失败");

        assert_eq!(runs, 1, "不批就不该再跑一趟");
        assert_eq!(effects.asked, vec!["call1:outside".to_owned()]);
        assert_eq!(result.output, expected);
        assert!(!result.ok);
        assert!(!result.output.contains(RETRY_NOTE));
        assert_eq!(
            effects.recorded,
            vec![
                "requested:call1:outside".to_owned(),
                "settled:sandbox_denied:denied".to_owned(),
            ]
        );
    }

    #[test]
    fn an_aborted_turn_settles_as_denied_without_asking() {
        let input = json!({ "command": "Set-Content out.txt hello" });
        let context = sample_context(&input);
        let mut effects = FakeEffects {
            aborted: true,
            approve: true,
            ..FakeEffects::default()
        };
        let mut runs = 0;
        let result = run_escape_flow(&mut effects, &context, |_| {
            runs += 1;
            denied(SandboxDenialKind::WriteDenied)
        })
        .expect("落账不失败");

        assert_eq!(runs, 1);
        assert!(effects.asked.is_empty(), "中止后不再弹窗");
        // 请求条目照写（Node 先 append 再查中止），结算按不批落账
        assert_eq!(
            effects.recorded,
            vec![
                "requested:call1:outside".to_owned(),
                "settled:sandbox_denied:denied".to_owned(),
            ]
        );
        assert!(!result.ok);
    }

    #[test]
    fn the_approval_of_an_escape_follows_the_retried_run() {
        let input = json!({ "command": "rm out.txt" });
        let context = sample_context(&input);
        let mut effects = FakeEffects {
            approve: true,
            ..FakeEffects::default()
        };
        let result = run_escape_flow(&mut effects, &context, |sandbox| match sandbox {
            false => denied(SandboxDenialKind::DeleteDenied),
            true => ToolOutcome::text_fail("boom".to_owned()),
        })
        .expect("落账不失败");

        assert!(result.output.starts_with(RETRY_NOTE));
        assert!(!result.ok, "重跑失败时 approved 也记 false");
        assert_eq!(
            effects.recorded,
            vec![
                "requested:call1:outside".to_owned(),
                "settled:sandbox_escape:approved".to_owned(),
            ]
        );
    }

    #[test]
    fn the_plan_uses_the_outside_call_id_and_the_denial_evidence() {
        let input = json!({ "command": "Set-Content out.txt hello" });
        let context = sample_context(&input);
        let plan = plan(&context, &denied(SandboxDenialKind::WriteDenied)).expect("有拒绝");

        assert_eq!(plan.call_id, "call1:outside");
        assert_eq!(plan.request.call_id, "call1:outside");
        assert_eq!(plan.request.session_id, "session-1");
        assert_eq!(plan.request.workspace.as_deref(), Some("C:/ws"));
        assert_eq!(plan.request.tool, "run_command");
        assert_eq!(plan.request.diff, None);
        assert_eq!(
            plan.escape,
            SandboxEscape {
                command: "Set-Content out.txt hello".to_owned(),
                detail: "Set-Content : Access is denied.".to_owned(),
            }
        );
    }

    #[test]
    fn a_missing_or_non_string_command_still_renders_like_js() {
        let missing = json!({});
        assert_eq!(command_text(&missing), "");
        let numeric = json!({ "command": 42 });
        assert_eq!(command_text(&numeric), "42");
        let object = json!({ "command": { "a": 1 } });
        assert_eq!(command_text(&object), "[object Object]");
    }

    #[test]
    fn the_recorded_entries_keep_the_node_key_order() {
        let input = json!({ "command": "Set-Content out.txt hello" });
        let context = sample_context(&input);
        let plan = plan(&context, &denied(SandboxDenialKind::WriteDenied)).expect("有拒绝");

        assert_eq!(
            JsValue::object(requested_entry(&context, &plan))
                .stringify()
                .expect("对象可序列化"),
            concat!(
                r#"{"turnId":"turn-1","callId":"call1:outside","tool":"run_command","#,
                r#""input":{"command":"Set-Content out.txt hello"},"#,
                r#""sandboxEscape":{"command":"Set-Content out.txt hello","#,
                r#""detail":"Set-Content : Access is denied."}}"#
            )
        );

        let denied_settlement = settle(denied(SandboxDenialKind::WriteDenied), None);
        assert_eq!(
            JsValue::object(settlement_options(&context, &denied_settlement))
                .stringify()
                .expect("对象可序列化"),
            r#"{"turnId":"turn-1","reason":"sandbox_denied"}"#
        );
        let escaped = settle(
            ToolOutcome::text_ok("bypass-ok".to_owned()),
            Some(ToolOutcome::text_ok("ok".to_owned())),
        );
        assert_eq!(
            JsValue::object(settlement_options(&context, &escaped))
                .stringify()
                .expect("对象可序列化"),
            r#"{"turnId":"turn-1","reason":"sandbox_escape"}"#
        );

        // 没有 turnId 时两个条目都不带这个键（Node 的 `...(turnId ? { turnId } : {})`）
        let outside_turn = EscapeContext {
            turn_id: None,
            ..context
        };
        assert_eq!(
            JsValue::object(requested_entry(&outside_turn, &plan))
                .stringify()
                .expect("对象可序列化"),
            concat!(
                r#"{"callId":"call1:outside","tool":"run_command","#,
                r#""input":{"command":"Set-Content out.txt hello"},"#,
                r#""sandboxEscape":{"command":"Set-Content out.txt hello","#,
                r#""detail":"Set-Content : Access is denied."}}"#
            )
        );
        assert_eq!(
            JsValue::object(settlement_options(&outside_turn, &denied_settlement))
                .stringify()
                .expect("对象可序列化"),
            r#"{"reason":"sandbox_denied"}"#
        );
    }
}
