//! 五个虚拟工具的**纯逻辑部分**：`update_plan` / `context_status` / `diagnostics` /
//! `ask_user` / `task`。
//!
//! 这五个里只有 `update_plan` 与 `diagnostics` 是 `executeTool` 的 case；`context_status`
//! 与 `ask_user` 是 runtime 的虚拟工具、`task` 由 runtime 调度子 Agent。它们的共同点是
//! 「入参校验 + 文案」都在工具层，副作用（压缩、挂起回合、派生子 Agent）不在：
//!
//! - `context_status`：入参门禁 + 用量看板文案（由调用方喂用量锚点）；
//! - `ask_user`：题目归一化走 [`meow_tools::ask`]，这里补兜底题与答案拼装；
//! - `diagnostics`：只做 `executeTool` 的入参整形，LSP 扫描由调用方注入；
//! - `task`：入参门禁（`validateToolInput("task", …)`）与拒绝文案（`formatToolRejection`）。

use serde_json::{Map, Value};

use crate::jsutil::trim_js;
use crate::result::ToolResult;

// ---------------------------------------------------------------------------
// update_plan
// ---------------------------------------------------------------------------

/// `update_plan`：计划由 agent runtime 处理，工具层只回一句确认。
pub fn update_plan() -> ToolResult {
    ToolResult::output_first("Plan updates are handled by the agent runtime.", true)
}

// ---------------------------------------------------------------------------
// diagnostics
// ---------------------------------------------------------------------------

/// `executeTool` 转发给 `runDiagnosticsTool` 的入参形状。
#[derive(Debug, Clone, PartialEq)]
pub struct DiagnosticsRequest {
    /// `typeof args.path === "string" ? args.path : "."`
    pub target: String,
    /// `args.maxResults` 原样透传（`undefined` 记成 `None`）
    pub max_results: Option<Value>,
    pub allow_outside_workspace: bool,
}

impl DiagnosticsRequest {
    pub fn to_value(&self) -> Value {
        let mut map = Map::new();
        map.insert("target".to_owned(), Value::String(self.target.clone()));
        map.insert(
            "maxResults".to_owned(),
            self.max_results.clone().unwrap_or(Value::Null),
        );
        map.insert(
            "allowOutsideWorkspace".to_owned(),
            Value::Bool(self.allow_outside_workspace),
        );
        Value::Object(map)
    }
}

/// `diagnostics` case 的入参整形。
pub fn diagnostics_request(args: &Value, allow_outside_workspace: bool) -> DiagnosticsRequest {
    DiagnosticsRequest {
        target: args
            .get("path")
            .and_then(Value::as_str)
            .unwrap_or(".")
            .to_owned(),
        max_results: args.get("maxResults").cloned(),
        allow_outside_workspace,
    }
}

/// `diagnostics` 工具入口：整形后交给注入的 LSP 扫描器。
pub fn diagnostics_tool(
    args: &Value,
    allow_outside_workspace: bool,
    runner: &dyn Fn(&DiagnosticsRequest) -> ToolResult,
) -> ToolResult {
    runner(&diagnostics_request(args, allow_outside_workspace))
}

// ---------------------------------------------------------------------------
// context_status
// ---------------------------------------------------------------------------

/// `context_status` 的入参门禁（`validateToolInput` 的 `context_status` 分支）。
pub fn validate_context_status_input(raw: Option<&str>) -> Result<Value, String> {
    let args = parse_tool_arguments(raw)?;
    // `args.action ?? "status"`：`??` 把 null 也当成缺省
    let action = match args.get("action") {
        None | Some(Value::Null) => "status".to_owned(),
        Some(other) => crate::jsutil::js_string(other),
    };
    if action != "status" && action != "compact" {
        return Err("argument \"action\" must be one of: status, compact.".to_owned());
    }
    Ok(args)
}

/// 上下文用量的拆解（`getContextUsage()` 里工具层要用的字段）。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ContextBreakdown {
    pub system: f64,
    pub tools: f64,
    pub skills: f64,
    pub messages: f64,
    pub other: f64,
}

/// 会话正文的细分（按工具名归因）。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ContextMessageDetail {
    pub tool_results: Vec<(String, f64)>,
    pub assistant_text: f64,
    pub user_text: f64,
    pub injected: f64,
    pub media: f64,
    pub other: f64,
}

/// `getContextUsage()` 的等价物。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ContextUsage {
    pub used_tokens: f64,
    /// 上下文窗口；`None` = 未知
    pub context_window: Option<f64>,
    /// `"usage"` = provider 上报，其余按估算
    pub source: String,
    pub breakdown: ContextBreakdown,
    pub message_detail: Option<ContextMessageDetail>,
    pub recommended_compaction: bool,
}

/// `action=compact` 时要看的回合状态。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ContextStatusState {
    pub has_active_turn: bool,
    pub compacting: bool,
    pub has_uncompacted_messages: bool,
}

fn number_text(value: f64) -> String {
    crate::jsutil::js_number_to_string(value)
}

/// `contextStatusOutput()`：两行汇总 + 可选的「谁在吃」+ 一行建议。
pub fn context_status_output(usage: &ContextUsage) -> String {
    let window = usage.context_window.filter(|window| *window != 0.0);
    let remaining = window.map(|window| (window - usage.used_tokens).max(0.0));
    let percent = window.map(|window| (usage.used_tokens / window * 100.0).round());
    let head = match (window, remaining, percent) {
        (Some(window), Some(remaining), Some(percent)) => format!(
            "Context usage: {} tokens used of {} ({}% used, {} remaining)",
            number_text(usage.used_tokens),
            number_text(window),
            number_text(percent),
            number_text(remaining)
        ),
        _ => format!(
            "Context usage: {} tokens used (context window unknown)",
            number_text(usage.used_tokens)
        ),
    };
    let source = if usage.source == "usage" {
        " [provider-reported]"
    } else {
        " [estimated]"
    };

    let mut lines = vec![
        format!("{head}{source}"),
        format!(
            "Breakdown: system {}, tool schemas {}, skills {}, conversation {}, other {} (estimated).",
            number_text(usage.breakdown.system),
            number_text(usage.breakdown.tools),
            number_text(usage.breakdown.skills),
            number_text(usage.breakdown.messages),
            number_text(usage.breakdown.other)
        ),
    ];

    // 细分类只报占比最高的几项：看板要回答的是「谁在吃」，不是给全量账本。
    // 排序必须稳定：JS 的 `sort` 在等值时保持插入序。
    if let Some(detail) = &usage.message_detail {
        let mut buckets: Vec<(String, f64)> = detail
            .tool_results
            .iter()
            .take(3)
            .map(|(name, tokens)| (format!("{name} output"), *tokens))
            .collect();
        buckets.push(("assistant text".to_owned(), detail.assistant_text));
        buckets.push(("user text".to_owned(), detail.user_text));
        buckets.push(("injected context".to_owned(), detail.injected));
        buckets.push(("media".to_owned(), detail.media));
        buckets.push(("tool call args".to_owned(), detail.other));
        buckets.retain(|(_, tokens)| *tokens > 0.0);
        buckets.sort_by(|left, right| {
            right
                .1
                .partial_cmp(&left.1)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        buckets.truncate(4);
        if !buckets.is_empty() {
            lines.push(format!(
                "Largest in conversation (estimated tokens): {}.",
                buckets
                    .iter()
                    .map(|(label, tokens)| format!("{label} {}", number_text(*tokens)))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
    }

    lines.push(if usage.recommended_compaction {
        "Recommendation: past 85% of the window. Finish the current step, avoid bulk reads, and wrap up or start a new session; older tool results are compacted automatically on overflow.".to_owned()
    } else {
        "Recommendation: enough headroom for now.".to_owned()
    });
    lines.join("\n")
}

/// `contextStatusOutputFor(input)`。
pub fn context_status_output_for(
    input: &Value,
    usage: &ContextUsage,
    state: ContextStatusState,
) -> String {
    let action = input
        .get("action")
        .map(crate::jsutil::js_string)
        .unwrap_or_else(|| "status".to_owned());
    if action != "compact" {
        return context_status_output(usage);
    }
    if !state.has_active_turn {
        return "No active turn: use the compact command (POST /session/compact) instead."
            .to_owned();
    }
    if state.compacting {
        return "Context compaction is already running.".to_owned();
    }
    if !state.has_uncompacted_messages {
        return "Nothing to compact yet.".to_owned();
    }
    "Context compaction scheduled: it will run at the next safe point (after the current tool batch), before the next model request. Keep working; no need to wait or poll.".to_owned()
}

// ---------------------------------------------------------------------------
// ask_user
// ---------------------------------------------------------------------------

/// 归一化失败时的兜底题：模型没给有效题目时也不能让回合挂死。
pub const ASK_FALLBACK_QUESTION: &str = "请补充说明你的需求";

/// `ask_user` 的题目：归一化 + 空列表兜底。
pub fn ask_user_questions(input: &Value) -> Vec<Value> {
    let questions = meow_tools::ask::normalize_ask_questions(input);
    if questions.is_empty() {
        let mut entry = Map::new();
        entry.insert(
            "question".to_owned(),
            Value::String(ASK_FALLBACK_QUESTION.to_owned()),
        );
        entry.insert("options".to_owned(), Value::Array(Vec::new()));
        return vec![Value::Object(entry)];
    }
    questions
}

/// 答案拼装：`${index + 1}. ${question}\n   → ${answer.trim() || "（未回答）"}`。
pub fn format_ask_answers(questions: &[Value], answers: &[String]) -> String {
    questions
        .iter()
        .enumerate()
        .map(|(index, item)| {
            let question = item
                .get("question")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let answer = answers
                .get(index)
                .map(|text| trim_js(text))
                .filter(|text| !text.is_empty())
                .unwrap_or("（未回答）");
            format!("{}. {question}\n   → {answer}", index + 1)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// `ask_user` 工具入口：题目与答案拼装（挂起回合由调用方负责）。
pub fn ask_user_tool(input: &Value, answers: &[String]) -> (Vec<Value>, String) {
    let questions = ask_user_questions(input);
    let output = format_ask_answers(&questions, answers);
    (questions, output)
}

// ---------------------------------------------------------------------------
// task
// ---------------------------------------------------------------------------

const TASK_MODES: [&str; 7] = [
    "spawn",
    "resume",
    "fork",
    "wait",
    "list",
    "interrupt",
    "stop",
];

/// `validateToolInput` 的公共前半段：解析 JSON + 必须是对象。
pub fn parse_tool_arguments(raw: Option<&str>) -> Result<Value, String> {
    let text = trim_js(raw.unwrap_or(""));
    let parsed: Value = if text.is_empty() {
        Value::Object(Map::new())
    } else {
        serde_json::from_str(text)
            .map_err(|error| format!("tool arguments are not valid JSON ({error})."))?
    };
    if !parsed.is_object() {
        return Err("tool arguments must be a JSON object.".to_owned());
    }
    Ok(parsed)
}

/// `validateToolInput("task", raw)`。
pub fn validate_task_input(raw: Option<&str>) -> Result<Value, String> {
    let args = parse_tool_arguments(raw)?;
    let mode = match args.get("mode") {
        None | Some(Value::Null) => "spawn".to_owned(),
        Some(other) => crate::jsutil::js_string(other),
    };
    if !TASK_MODES.contains(&mode.as_str()) {
        return Err(
            "argument \"mode\" must be one of: spawn, resume, fork, wait, list, interrupt, stop."
                .to_owned(),
        );
    }
    let required: &[&str] = match mode.as_str() {
        "wait" | "interrupt" | "stop" => &["agent_id"],
        "resume" => &["description", "agent_id"],
        "list" => &[],
        _ => &["description"],
    };
    for field in required {
        let value = args.get(*field);
        match value.and_then(Value::as_str) {
            None => {
                return Err(format!(
                    "missing required string argument \"{field}\" (required: {}).",
                    required.join(", ")
                ));
            }
            Some(text) if trim_js(text).is_empty() => {
                return Err(format!("argument \"{field}\" must not be empty."));
            }
            Some(_) => {}
        }
    }
    Ok(args)
}

/// 拒绝类别（`ToolRejectionKind`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RejectionKind {
    InvalidArguments,
    Unavailable,
}

impl RejectionKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::InvalidArguments => "invalid_arguments",
            Self::Unavailable => "unavailable",
        }
    }
}

/// 原始参数压平后的上限。
const RAW_ARGUMENT_LIMIT: usize = 240;

/// `clipRawArguments`：压平换行后截断（多行 JSON 会把「一行一条指令」的格式打散）。
fn clip_raw_arguments(raw: &str) -> String {
    let flat = trim_js(&crate::jsutil::collapse_js_space(raw)).to_owned();
    if crate::jsutil::utf16_len(&flat) <= RAW_ARGUMENT_LIMIT {
        return flat;
    }
    format!("{}…", crate::jsutil::slice_utf16(&flat, RAW_ARGUMENT_LIMIT))
}

/// `formatToolRejection`：错误类别 + 工具名 + 收到的参数 + 怎么修 + 当前可用工具。
pub fn format_tool_rejection(
    tool: &str,
    kind: RejectionKind,
    reason: &str,
    raw_arguments: Option<&str>,
    available_tools: Option<&[String]>,
    max_tools: Option<usize>,
) -> String {
    let mut lines = vec![
        format!("Tool call rejected ({}).", kind.as_str()),
        format!("Tool: {tool}"),
        format!("Reason: {reason}"),
    ];
    if let Some(raw) = raw_arguments
        && !trim_js(raw).is_empty()
    {
        lines.push(format!("Arguments received: {}", clip_raw_arguments(raw)));
    }
    lines.push(match kind {
        RejectionKind::InvalidArguments => format!(
            "Fix: send one JSON object with double-quoted keys, no trailing commas, and every required field present; then call {tool} again."
        ),
        RejectionKind::Unavailable => "Fix: pick a tool from the list below, or call tool_search to discover deferred tools. Do not retry the same unavailable name.".to_owned(),
    });
    if let Some(tools) = available_tools.filter(|tools| !tools.is_empty()) {
        let max = max_tools.unwrap_or(20);
        let shown: Vec<&str> = tools.iter().take(max).map(String::as_str).collect();
        let suffix = if tools.len() > shown.len() {
            ", …"
        } else {
            ""
        };
        lines.push(format!("Available now: {}{suffix}", shown.join(", ")));
    }
    lines.join("\n")
}

/// `task` 的入参门禁 + 拒绝文案（子 Agent 调度不在本批范围）。
pub fn task_input_outcome(raw: Option<&str>) -> (bool, Option<String>, Option<String>) {
    match validate_task_input(raw) {
        Ok(_) => (true, None, None),
        Err(error) => {
            let rejection = format_tool_rejection(
                "task",
                RejectionKind::InvalidArguments,
                &error,
                raw,
                None,
                None,
            );
            (false, Some(error), Some(rejection))
        }
    }
}

/// `task` 的形状校验结果：拒绝时回一段可纠错的文本，否则交给调用方调度。
pub fn task_tool(raw: Option<&str>) -> ToolResult {
    match validate_task_input(raw) {
        Ok(_) => ToolResult::ok_first("", true),
        Err(error) => ToolResult::ok_first(
            format_tool_rejection(
                "task",
                RejectionKind::InvalidArguments,
                &error,
                raw,
                None,
                None,
            ),
            false,
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn update_plan_is_a_constant() {
        let result = update_plan();
        assert!(result.ok);
        assert_eq!(
            result.output,
            "Plan updates are handled by the agent runtime."
        );
    }

    #[test]
    fn diagnostics_only_shapes_the_request() {
        assert_eq!(
            diagnostics_request(&json!({}), false),
            DiagnosticsRequest {
                target: ".".to_owned(),
                max_results: None,
                allow_outside_workspace: false,
            }
        );
        assert_eq!(
            diagnostics_request(&json!({ "path": 123 }), true).target,
            "."
        );
        assert_eq!(
            diagnostics_request(&json!({ "path": "sub", "maxResults": 3 }), true).max_results,
            Some(json!(3))
        );
    }

    #[test]
    fn task_validation_matches_node() {
        assert!(validate_task_input(Some(r#"{"description":"d"}"#)).is_ok());
        assert_eq!(
            validate_task_input(Some("{}")).unwrap_err(),
            "missing required string argument \"description\" (required: description)."
        );
        assert_eq!(
            validate_task_input(Some(r#"{"mode":"nope"}"#)).unwrap_err(),
            "argument \"mode\" must be one of: spawn, resume, fork, wait, list, interrupt, stop."
        );
        assert!(validate_task_input(Some(r#"{"mode":"list"}"#)).is_ok());
        assert_eq!(
            validate_task_input(Some("[1,2]")).unwrap_err(),
            "tool arguments must be a JSON object."
        );
        assert!(
            validate_task_input(Some("{not json"))
                .unwrap_err()
                .starts_with("tool arguments are not valid JSON (")
        );
    }

    #[test]
    fn context_status_reports_the_top_buckets() {
        let usage = ContextUsage {
            used_tokens: 1234.0,
            context_window: Some(200_000.0),
            source: "usage".to_owned(),
            breakdown: ContextBreakdown {
                system: 100.0,
                tools: 200.0,
                skills: 30.0,
                messages: 800.0,
                other: 104.0,
            },
            message_detail: Some(ContextMessageDetail {
                tool_results: vec![
                    ("read_file".to_owned(), 400.0),
                    ("run_command".to_owned(), 250.0),
                    ("grep".to_owned(), 120.0),
                    ("list_dir".to_owned(), 30.0),
                ],
                assistant_text: 90.0,
                user_text: 60.0,
                injected: 20.0,
                media: 0.0,
                other: 10.0,
            }),
            recommended_compaction: false,
        };
        let text = context_status_output(&usage);
        assert!(text.starts_with(
            "Context usage: 1234 tokens used of 200000 (1% used, 198766 remaining) [provider-reported]"
        ));
        assert!(text.contains(
            "Largest in conversation (estimated tokens): read_file output 400, run_command output 250, grep output 120, assistant text 90."
        ));
        assert!(text.ends_with("Recommendation: enough headroom for now."));
    }

    #[test]
    fn compact_action_answers_from_the_turn_state() {
        let usage = ContextUsage::default();
        let state = ContextStatusState {
            has_active_turn: true,
            compacting: false,
            has_uncompacted_messages: true,
        };
        assert!(
            context_status_output_for(&json!({ "action": "compact" }), &usage, state)
                .starts_with("Context compaction scheduled")
        );
        assert_eq!(
            context_status_output_for(
                &json!({ "action": "compact" }),
                &usage,
                ContextStatusState {
                    has_active_turn: false,
                    ..state
                }
            ),
            "No active turn: use the compact command (POST /session/compact) instead."
        );
        assert_eq!(
            context_status_output_for(
                &json!({ "action": "compact" }),
                &usage,
                ContextStatusState {
                    compacting: true,
                    ..state
                }
            ),
            "Context compaction is already running."
        );
        assert_eq!(
            context_status_output_for(
                &json!({ "action": "compact" }),
                &usage,
                ContextStatusState {
                    has_uncompacted_messages: false,
                    ..state
                }
            ),
            "Nothing to compact yet."
        );
    }

    #[test]
    fn ask_user_falls_back_and_formats_answers() {
        let (questions, output) = ask_user_tool(&json!({}), &[]);
        assert_eq!(questions.len(), 1);
        assert_eq!(output, "1. 请补充说明你的需求\n   → （未回答）");

        let (questions, output) = ask_user_tool(
            &json!({ "question": "Q1", "options": ["a"] }),
            &["  ".to_owned()],
        );
        assert_eq!(questions.len(), 1);
        assert_eq!(output, "1. Q1\n   → （未回答）");
    }

    #[test]
    fn rejection_text_lists_everything_the_model_needs() {
        let text = format_tool_rejection(
            "task",
            RejectionKind::InvalidArguments,
            "bad",
            Some("{not json"),
            Some(&["a".to_owned(), "b".to_owned()]),
            Some(1),
        );
        assert!(
            text.starts_with("Tool call rejected (invalid_arguments).\nTool: task\nReason: bad")
        );
        assert!(text.contains("Arguments received: {not json"));
        assert!(text.ends_with("Available now: a, …"));
    }
}
