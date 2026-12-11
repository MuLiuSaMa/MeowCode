//! `task` 派发契约（`fixtures/task/task-contract.json`）：用 Node 真实跑出来的
//! 入参门禁、并发准入、prompt 派生、回执文案与事件 payload 重放 Rust 实现。
//!
//! 比什么：
//! - `validate`：结构校验的接受/拒绝与逐字节原因；
//! - `reject`：模型可见的拒绝文案（含原始参数截断）；
//! - `note`：并发占用提示；
//! - `spawn`：`prepare_task` 的准入、派生 prompt、成功/后台/启动失败回执与
//!   `subagent_started` / `subagent_completed` 事件；
//! - `receipt`：`completeSubagent` 的完成/中止/失败回执与后台通知。
//!
//! 不比什么：
//! - JSON 语法错误的 V8 措辞（fixture 只记「拒绝」这件事）；
//! - 生成的 agentId 与时间戳（录制时已归一成固定值）。

use meow_core::task::{
    PlanStep, TaskArgs, TaskContext, TaskDispatch, TaskPreparation, TaskResult, TaskState,
    aborted_receipt, background_completion_note, background_receipt, completed_receipt,
    failed_run_receipt, finish_receipt, format_invalid_arguments_rejection, prepare_task,
    restore_start_failure, start_failed_receipt, starts_left_note, subagent_completed_event,
    subagent_started_event, validate_task_input,
};
use meow_events::{SubagentStatus, UsageSummary};
use serde_json::{Value, json};

const FIXED_ID: &str = "00000000-0000-4000-8000-000000000000";
const FIXED_STARTED: &str = "2026-01-01T00:00:00.000Z";
const FIXED_ENDED: &str = "2026-01-01T00:00:01.000Z";
const FIXED_DURATION: u64 = 1000;
const CALL_ID: &str = "call-task";

fn fixture() -> Value {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("fixtures")
        .join("task")
        .join("task-contract.json");
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("读不到 {}：{error}", path.display()));
    serde_json::from_str(&text).expect("task fixture 不是合法 JSON")
}

fn state_of(case: &Value) -> TaskState {
    let state = &case["state"];
    TaskState {
        profile_name: state["profileName"]
            .as_str()
            .expect("profileName")
            .to_owned(),
        max_foreground: state["maxForeground"].as_u64().expect("maxForeground") as u32,
        live_foreground: state["liveForeground"].as_u64().expect("liveForeground") as u32,
        live_background: state["liveBackground"].as_u64().expect("liveBackground") as u32,
        starting: state["starting"].as_u64().expect("starting") as u32,
        started_this_turn: state["startedThisTurn"].as_u64().expect("startedThisTurn") as u32,
        budget: state["budget"].as_u64().expect("budget") as u32,
        task_tool_enabled: state["taskToolEnabled"].as_bool().expect("taskToolEnabled"),
        allowed_roles: state["allowedRoles"]
            .as_array()
            .expect("allowedRoles")
            .iter()
            .map(|role| role.as_str().expect("role").to_owned())
            .collect(),
    }
}

fn context_of(case: &Value) -> TaskContext {
    let session = &case["session"];
    TaskContext {
        parent_goal: session["parentGoal"].as_str().map(str::to_owned),
        plan: session["plan"]["steps"]
            .as_array()
            .map(|steps| {
                steps
                    .iter()
                    .map(|step| PlanStep {
                        title: step["title"].as_str().unwrap_or_default().to_owned(),
                        status: step["status"].as_str().unwrap_or_default().to_owned(),
                    })
                    .collect()
            })
            .unwrap_or_default(),
        agent_id: FIXED_ID.to_owned(),
        started_at: FIXED_STARTED.to_owned(),
    }
}

fn usage_of(value: &Value) -> Option<UsageSummary> {
    value
        .is_object()
        .then(|| serde_json::from_value(value.clone()).expect("usage 形状不对"))
}

fn status_of(name: &str) -> SubagentStatus {
    match name {
        "running" => SubagentStatus::Running,
        "completed" => SubagentStatus::Completed,
        "aborted" => SubagentStatus::Aborted,
        "interrupted" => SubagentStatus::Interrupted,
        _ => SubagentStatus::Failed,
    }
}

fn args_of(case: &Value) -> TaskArgs {
    validate_task_input(case["args"].as_str().expect("args")).expect("fixture 参数应当过门禁")
}

fn assert_result(name: &str, actual: &TaskResult, expected: &str) {
    assert_eq!(actual.to_json(), expected, "case {name}: result");
}

fn assert_events(name: &str, actual: &[String], expected: &[Value]) {
    let expected = expected
        .iter()
        .map(|event| event.as_str().expect("event 是字符串").to_owned())
        .collect::<Vec<_>>();
    assert_eq!(actual, expected, "case {name}: events");
}

#[test]
fn validate_cases_match_fixture() {
    for case in fixture()["cases"].as_array().expect("cases") {
        if case["op"] != "validate" {
            continue;
        }
        let name = case["name"].as_str().expect("name");
        let expected: Value =
            serde_json::from_str(case["result"].as_str().expect("result")).expect("result json");
        let actual = validate_task_input(case["raw"].as_str().expect("raw"));
        match (expected["ok"].as_bool().expect("ok"), actual) {
            (true, Ok(args)) => {
                assert_eq!(
                    args.mode.as_str(),
                    expected["mode"].as_str().expect("mode"),
                    "case {name}: mode"
                );
            }
            (false, Err(error)) => {
                if let Some(reason) = expected["error"].as_str() {
                    assert_eq!(error.reason(), reason, "case {name}: reason");
                }
            }
            (expected_ok, actual) => panic!("case {name}: 期望 ok={expected_ok}，实际 {actual:?}"),
        }
    }
}

#[test]
fn rejection_cases_match_fixture() {
    for case in fixture()["cases"].as_array().expect("cases") {
        if case["op"] != "reject" {
            continue;
        }
        let actual = format_invalid_arguments_rejection(
            case["reason"].as_str().expect("reason"),
            case["raw"].as_str().expect("raw"),
        );
        assert_eq!(
            actual,
            case["result"].as_str().expect("result"),
            "case {}",
            case["name"].as_str().unwrap_or_default()
        );
    }
}

#[test]
fn note_cases_match_fixture() {
    for case in fixture()["cases"].as_array().expect("cases") {
        if case["op"] != "note" {
            continue;
        }
        let state = TaskState {
            profile_name: "标准 Agent".to_owned(),
            max_foreground: case["max"].as_u64().expect("max") as u32,
            live_foreground: case["live"].as_u64().expect("live") as u32,
            live_background: 0,
            starting: 0,
            started_this_turn: case["started"].as_u64().expect("started") as u32,
            budget: 8,
            task_tool_enabled: true,
            allowed_roles: Vec::new(),
        };
        assert_eq!(
            starts_left_note(&state),
            case["result"].as_str().expect("result"),
            "case {}",
            case["name"].as_str().unwrap_or_default()
        );
    }
}

#[test]
fn receipt_cases_match_fixture() {
    for case in fixture()["cases"].as_array().expect("cases") {
        if case["op"] != "receipt" {
            continue;
        }
        let name = case["name"].as_str().expect("name");
        let expected = &case["result"];
        let status = status_of(case["status"].as_str().expect("status"));
        let report = case["report"].as_str().expect("report");
        let error = case["error"].as_str();
        let usage = usage_of(&case["usage"]);
        let result = match status {
            SubagentStatus::Completed => {
                let result = completed_receipt(report, FIXED_ID);
                match usage.clone() {
                    Some(usage) => result.with_usage(usage),
                    None => result,
                }
            }
            SubagentStatus::Aborted => aborted_receipt(),
            _ => failed_run_receipt(error, report),
        };
        assert_result(
            name,
            &result,
            expected["result"].as_str().expect("result json"),
        );

        let dispatch = TaskDispatch {
            mode: meow_core::task::TaskMode::Spawn,
            agent_id: FIXED_ID.to_owned(),
            description: case["description"].as_str().unwrap_or("Look").to_owned(),
            prompt: "do it".to_owned(),
            agent_type: Some("general".to_owned()),
            background: case["background"].as_bool().unwrap_or(false),
            lane_id: None,
            provider: None,
            reasoning_effort: None,
            started_at: FIXED_STARTED.to_owned(),
        };
        let events = vec![
            subagent_completed_event(
                "sess-task",
                CALL_ID,
                &dispatch,
                status,
                report,
                error,
                FIXED_ENDED,
                FIXED_DURATION,
                usage,
            )
            .to_json_string(),
        ];
        assert_events(
            name,
            &events,
            expected["events"].as_array().expect("events"),
        );

        let note = expected["note"].as_str().map(str::to_owned);
        let actual_note =
            background_completion_note(&dispatch.description, status, report, error, FIXED_ID);
        assert_eq!(
            if case["background"].as_bool().unwrap_or(false) {
                Some(actual_note)
            } else {
                None
            },
            note,
            "case {name}: note"
        );
    }
}

#[test]
fn spawn_cases_match_fixture() {
    for case in fixture()["cases"].as_array().expect("cases") {
        if case["op"] != "spawn" {
            continue;
        }
        let name = case["name"].as_str().expect("name");
        let expected = &case["result"];
        let mut state = state_of(case);
        let prepared = prepare_task(&mut state, args_of(case), &context_of(case));
        let mut events = Vec::new();
        let begin = &case["begin"];
        let kind = begin["kind"].as_str().expect("begin.kind");

        match prepared {
            TaskPreparation::Receipt(result) => {
                assert_result(
                    name,
                    &result,
                    expected["result"].as_str().expect("result json"),
                );
            }
            TaskPreparation::Dispatch(dispatch) => {
                assert_eq!(dispatch.agent_id, FIXED_ID, "case {name}: agent id");
                let result = match kind {
                    "start_error" => {
                        restore_start_failure(&mut state);
                        start_failed_receipt(begin["error"].as_str().expect("begin.error"))
                    }
                    "background" => {
                        events.push(
                            subagent_started_event("sess-task", "sess-task", CALL_ID, &dispatch)
                                .to_json_string(),
                        );
                        let result = background_receipt(&dispatch, &state);
                        state.live_background += 1;
                        result
                    }
                    "completed" => {
                        events.push(
                            subagent_started_event("sess-task", "sess-task", CALL_ID, &dispatch)
                                .to_json_string(),
                        );
                        let report = begin["report"].as_str().expect("begin.report");
                        let usage = usage_of(&begin["usage"]);
                        let completed = match usage.clone() {
                            Some(usage) => completed_receipt(report, FIXED_ID).with_usage(usage),
                            None => completed_receipt(report, FIXED_ID),
                        };
                        events.push(
                            subagent_completed_event(
                                "sess-task",
                                CALL_ID,
                                &dispatch,
                                SubagentStatus::Completed,
                                report,
                                None,
                                FIXED_ENDED,
                                FIXED_DURATION,
                                usage,
                            )
                            .to_json_string(),
                        );
                        finish_receipt(completed, &state)
                    }
                    other => panic!("case {name}: 未支持的 begin.kind {other}"),
                };
                assert_result(
                    name,
                    &result,
                    expected["result"].as_str().expect("result json"),
                );
            }
            TaskPreparation::Query(query) => panic!("case {name}: 不应返回 {query:?}"),
        }

        assert_events(
            name,
            &events,
            expected["events"].as_array().expect("events"),
        );
        let next = json!({
            "budget": state.budget,
            "startedThisTurn": state.started_this_turn,
            "liveForeground": state.live_foreground,
            "liveBackground": state.live_background,
        });
        assert_eq!(next, expected["next"], "case {name}: next state");
    }
}

#[test]
fn query_modes_do_not_touch_state() {
    let mut state = TaskState {
        profile_name: "标准 Agent".to_owned(),
        max_foreground: 3,
        live_foreground: 0,
        live_background: 0,
        starting: 0,
        started_this_turn: 0,
        budget: 8,
        task_tool_enabled: true,
        allowed_roles: Vec::new(),
    };
    let context = TaskContext {
        parent_goal: None,
        plan: Vec::new(),
        agent_id: FIXED_ID.to_owned(),
        started_at: FIXED_STARTED.to_owned(),
    };
    for (raw, mode) in [
        (r#"{"mode":"wait","agent_id":"abc","timeout_ms":5}"#, "wait"),
        (r#"{"mode":"list"}"#, "list"),
        (r#"{"mode":"interrupt","agent_id":"abc"}"#, "interrupt"),
        (r#"{"mode":"stop","agent_id":"abc"}"#, "stop"),
    ] {
        let args = validate_task_input(raw).expect("args");
        let TaskPreparation::Query(query) = prepare_task(&mut state, args, &context) else {
            panic!("{mode}: 应当是 Query");
        };
        assert_eq!(query.mode.as_str(), mode);
    }
    assert_eq!(state.budget, 8);
    assert_eq!(state.started_this_turn, 0);

    let args = validate_task_input(r#"{"mode":"wait","agent_id":"abc","timeout_ms":5}"#).unwrap();
    let TaskPreparation::Query(query) = prepare_task(&mut state, args, &context) else {
        panic!("wait 应当是 Query");
    };
    assert_eq!(query.timeout_ms, Some(1_000));
}

#[test]
fn resume_requires_budget_and_message() {
    let context = TaskContext {
        parent_goal: None,
        plan: Vec::new(),
        agent_id: FIXED_ID.to_owned(),
        started_at: FIXED_STARTED.to_owned(),
    };
    let args =
        validate_task_input(r#"{"mode":"resume","description":"Again","agent_id":"abc"}"#).unwrap();
    let TaskPreparation::Dispatch(dispatch) = prepare_task(
        &mut TaskState {
            profile_name: "标准 Agent".to_owned(),
            max_foreground: 3,
            live_foreground: 3,
            live_background: 0,
            starting: 0,
            started_this_turn: 0,
            budget: 8,
            task_tool_enabled: true,
            allowed_roles: Vec::new(),
        },
        args,
        &context,
    ) else {
        panic!("resume 不占前台并发名额");
    };
    assert_eq!(dispatch.mode.as_str(), "resume");
    assert_eq!(dispatch.prompt, "Again");
    assert_eq!(dispatch.agent_type, None);
}
