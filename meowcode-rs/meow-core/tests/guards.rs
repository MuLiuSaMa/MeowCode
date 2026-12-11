//! 循环护栏契约（↔ `fixtures/guards/cases.json`）。
//!
//! 23 条用例由 `scripts/rust-guards-contract.mjs record` 从 Node 的
//! `dist/agent/turn-budget.js` 与 `dist/agent/loop-guard.js` 直接跑出来：
//! 常量、`callSignature`、两条文案导出，加上 `TurnBudget` / `LoopGuard` 的
//! 场景回放（每一步的输出逐个比对）。这里只做逐字节回放，不做归一化。

use std::collections::HashMap;

use meow_core::guards::{
    ALTERNATING_REPEAT_REMIND, ALTERNATING_WINDOW, CACHE_READ_WEIGHT, LOOP_REMIND_AT,
    LOOP_STRONG_REMIND_AT, LOOP_WARN_AT, LoopGuard, MIN_PARTIAL_COVERAGE, RESULT_DEDUPE_TURNS,
    TURN_TOKEN_LIMIT_NOTE, TokenUsage, TurnBudget, alternating_reminder, call_signature,
    loop_block_message,
};
use serde::Deserialize;
use serde_json::Value;

#[derive(Deserialize)]
struct CaseTable {
    cases: Vec<Case>,
}

#[derive(Deserialize)]
struct Case {
    name: String,
    kind: String,
    input: Value,
    output: Value,
}

fn load() -> HashMap<String, Case> {
    let path =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../fixtures/guards/cases.json");
    let text = std::fs::read_to_string(&path).expect("fixture is readable");
    let table: CaseTable = serde_json::from_str(&text).expect("fixture is valid JSON");
    assert!(!table.cases.is_empty(), "fixture has cases");
    table
        .cases
        .into_iter()
        .map(|case| (case.name.clone(), case))
        .collect()
}

/// 一步结果的外部形态：`null` / 字符串 / JS 数字文本。
fn entry(value: Value) -> String {
    match value {
        Value::Null => "null".to_owned(),
        Value::String(text) => text,
        Value::Number(number) => meow_events::js_number_text(number.as_f64().unwrap_or(f64::NAN)),
        other => other.to_string(),
    }
}

fn recorded(value: &Value) -> Vec<String> {
    value
        .as_array()
        .expect("scene output is an array")
        .iter()
        .map(|item| entry(item.clone()))
        .collect()
}

#[test]
fn constants_match_the_node_recordings() {
    let cases = load();
    let case = cases.get("constants").expect("constants case");
    let output = case.output.as_object().expect("constants object");
    assert_eq!(
        output.get("ALTERNATING_WINDOW").and_then(Value::as_u64),
        Some(ALTERNATING_WINDOW as u64)
    );
    assert_eq!(
        output.get("CACHE_READ_WEIGHT").and_then(Value::as_f64),
        Some(CACHE_READ_WEIGHT)
    );
    assert_eq!(
        output
            .get("ALTERNATING_REPEAT_REMIND")
            .and_then(Value::as_u64),
        Some(ALTERNATING_REPEAT_REMIND as u64)
    );
    assert_eq!(
        output.get("TURN_TOKEN_LIMIT_NOTE").and_then(Value::as_str),
        Some(TURN_TOKEN_LIMIT_NOTE)
    );
    assert_eq!(
        output.get("LOOP_REMIND_AT").and_then(Value::as_u64),
        Some(LOOP_REMIND_AT as u64)
    );
    assert_eq!(
        output.get("LOOP_WARN_AT").and_then(Value::as_u64),
        Some(LOOP_WARN_AT as u64)
    );
    assert_eq!(
        output.get("LOOP_STRONG_REMIND_AT").and_then(Value::as_u64),
        Some(LOOP_STRONG_REMIND_AT as u64)
    );
    assert_eq!(
        output.get("RESULT_DEDUPE_TURNS").and_then(Value::as_i64),
        Some(RESULT_DEDUPE_TURNS)
    );
    assert_eq!(
        output.get("MIN_PARTIAL_COVERAGE").and_then(Value::as_f64),
        Some(MIN_PARTIAL_COVERAGE)
    );
}

#[test]
fn signatures_and_messages_match_the_node_recordings() {
    let cases = load();
    for case in cases.values() {
        let actual = match case.kind.as_str() {
            "callSignature" => call_signature(
                case.input
                    .get("tool")
                    .and_then(Value::as_str)
                    .expect("tool"),
                case.input
                    .get("raw")
                    .and_then(Value::as_str)
                    .expect("raw args"),
            ),
            "alternatingReminder" => alternating_reminder(
                case.input
                    .get("tool")
                    .and_then(Value::as_str)
                    .expect("tool"),
                case.input
                    .get("count")
                    .and_then(Value::as_u64)
                    .expect("count") as usize,
            ),
            "loopBlockMessage" => loop_block_message(
                case.input
                    .get("tool")
                    .and_then(Value::as_str)
                    .expect("tool"),
            ),
            _ => continue,
        };
        assert_eq!(
            actual,
            case.output.as_str().expect("string output"),
            "{}",
            case.name
        );
    }
}

fn replay_budget(input: &Value) -> Vec<String> {
    let max_tokens = input.get("maxTokens").and_then(Value::as_f64);
    let mut budget = TurnBudget::new(max_tokens);
    let mut trace = Vec::new();
    for step in input
        .get("ops")
        .and_then(Value::as_array)
        .expect("ops array")
    {
        let text = match step.get("op").and_then(Value::as_str).expect("op") {
            "beginRound" => budget
                .begin_round()
                .map(str::to_owned)
                .unwrap_or_else(|| "null".to_owned()),
            "recordUsage" => {
                let field = |name: &str| step.get(name).and_then(Value::as_f64).unwrap_or(f64::NAN);
                let has = |name: &str| step.get(name).is_some();
                let usage = TokenUsage {
                    input_tokens: if has("inputTokens") {
                        field("inputTokens")
                    } else {
                        0.0
                    },
                    output_tokens: if has("outputTokens") {
                        field("outputTokens")
                    } else {
                        0.0
                    },
                    cache_read_tokens: if has("cacheReadTokens") {
                        field("cacheReadTokens")
                    } else {
                        0.0
                    },
                };
                budget.record_usage(Some(usage));
                meow_events::js_number_text(budget.used_tokens())
            }
            "rebase" => {
                budget.rebase(
                    step.get("used")
                        .and_then(Value::as_f64)
                        .expect("rebase target"),
                );
                meow_events::js_number_text(budget.used_tokens())
            }
            "observe" => budget
                .observe_call(
                    step.get("sig").and_then(Value::as_str).expect("sig"),
                    step.get("mutating")
                        .and_then(Value::as_bool)
                        .expect("mutating"),
                )
                .unwrap_or_else(|| "null".to_owned()),
            "used" => meow_events::js_number_text(budget.used_tokens()),
            other => panic!("unknown budget op {other}"),
        };
        trace.push(text);
    }
    trace
}

fn replay_loop(input: &Value) -> Vec<String> {
    let mut guard = LoopGuard::new();
    let mut trace = Vec::new();
    for step in input
        .get("ops")
        .and_then(Value::as_array)
        .expect("ops array")
    {
        let session = step
            .get("session")
            .and_then(Value::as_str)
            .expect("session");
        let text = match step.get("op").and_then(Value::as_str).expect("op") {
            "reset" => {
                guard.reset(session);
                "null".to_owned()
            }
            "note" => {
                let reminder = guard.note_result(
                    session,
                    step.get("tool").and_then(Value::as_str).expect("tool"),
                    step.get("input").expect("input"),
                    step.get("output").and_then(Value::as_str).expect("output"),
                );
                if reminder.is_empty() {
                    "null".to_owned()
                } else {
                    reminder
                }
            }
            "block" => guard
                .block_notice(
                    session,
                    step.get("tool").and_then(Value::as_str).expect("tool"),
                    step.get("input").expect("input"),
                )
                .unwrap_or_else(|| "null".to_owned()),
            other => panic!("unknown loop op {other}"),
        };
        trace.push(text);
    }
    trace
}

#[test]
fn budget_and_loop_scenes_match_the_node_recordings() {
    let cases = load();
    for case in cases.values() {
        let actual = match case.kind.as_str() {
            "budgetScene" => replay_budget(&case.input),
            "loopScene" => replay_loop(&case.input),
            _ => continue,
        };
        assert_eq!(actual, recorded(&case.output), "{}", case.name);
    }
}
