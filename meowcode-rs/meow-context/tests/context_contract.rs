//! 契约：Rust 重放 `scripts/rust-context-contract.mjs` 录下的上下文治理输入矩阵
//! （`fixtures/context/governance/`），输出按 JS 的 `JSON.stringify` 序列化后与 Node
//! 录制文本**逐字节**相等。
//!
//! 覆盖三块：
//! - 裁剪：`trimMessages` / `shrinkToolOutputs` / `collectOldToolOutputs`
//! - 压缩：`extractCompactionSummary` / `buildCompactionInstruction` /
//!   `compactionSummaryMaxTokens` / 常量 / 压缩点插入（`SessionStore.effectiveMessages`）
//! - 前缀快照：`diffPrefix` / `prefixChangeSegments`
//!
//! 录制：`node scripts/rust-context-contract.mjs record`；只比 Node：
//! `node scripts/rust-context-contract.mjs check`。

use std::collections::HashMap;

use meow_context::js;
use meow_context::{PrefixDiff, PrefixSnapshot, ShrinkOptions};
use serde_json::Value;

const CASES_JSON: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../fixtures/context/governance/cases.json"
));
const EXPECTED_JSON: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../fixtures/context/governance/expected.json"
));

/// 录制脚本要求的最小覆盖量：矩阵缩水说明有人删了用例。
const MIN_CASES: usize = 100;

fn parse(text: &str, what: &str) -> Value {
    serde_json::from_str(text).unwrap_or_else(|error| panic!("{what} 不是合法 JSON：{error}"))
}

/// `args[index]` 按 `ToNumber` 折算；缺省是 `undefined` → NaN。
fn number_arg(args: &[Value], index: usize) -> f64 {
    args.get(index).map(js::to_number).unwrap_or(f64::NAN)
}

/// 走 `??`（nullish）语义的入参：缺省与 `null` 都用默认值。
fn nullish_number_arg(args: &[Value], index: usize) -> Option<f64> {
    match args.get(index) {
        None | Some(Value::Null) => None,
        Some(value) => Some(js::to_number(value)),
    }
}

/// 走默认参数语义的入参：只有缺省（`undefined`）用默认值，显式 `null` 照 `ToNumber`。
fn default_number_arg(args: &[Value], index: usize) -> f64 {
    args.get(index).map(js::to_number).unwrap_or(0.0)
}

fn messages_arg(value: &Value) -> Vec<Value> {
    value
        .as_array()
        .unwrap_or_else(|| panic!("messages 入参必须是数组：{value}"))
        .clone()
}

fn text_arg(value: &Value) -> &str {
    value
        .as_str()
        .unwrap_or_else(|| panic!("文本入参必须是字符串：{value}"))
}

/// `shrinkToolOutputs` 的 options：`spilled` 在 fixture 里是普通对象，这里还原成 Map。
fn shrink_options(
    args: &[Value],
) -> (
    Option<usize>,
    Option<usize>,
    Option<HashMap<String, String>>,
) {
    let Some(options) = args.get(1).and_then(Value::as_object) else {
        return (None, None, None);
    };
    let keep = options
        .get("keepRecentUnits")
        .and_then(Value::as_u64)
        .map(|value| value as usize);
    let max_chars = options
        .get("maxChars")
        .and_then(Value::as_u64)
        .map(|value| value as usize);
    let spilled = options
        .get("spilled")
        .and_then(Value::as_object)
        .map(|map| {
            map.iter()
                .filter_map(|(key, value)| {
                    value.as_str().map(|text| (key.clone(), text.to_owned()))
                })
                .collect::<HashMap<_, _>>()
        });
    (keep, max_chars, spilled)
}

fn replay(case: &Value) -> Value {
    let function = case["fn"].as_str().expect("用例必须有 fn");
    let args = case["args"].as_array().expect("用例必须有 args 数组");
    match function {
        "trimMessages" => {
            let messages = messages_arg(&args[0]);
            let trimmed = meow_context::trim_messages(
                &messages,
                number_arg(args, 1),
                nullish_number_arg(args, 2),
                default_number_arg(args, 3),
            );
            Value::Array(trimmed)
        }
        "shrinkToolOutputs" => {
            let messages = messages_arg(&args[0]);
            let (keep_recent_units, max_chars, spilled) = shrink_options(args);
            let options = ShrinkOptions {
                keep_recent_units,
                max_chars,
                spilled: spilled.as_ref(),
            };
            let result = meow_context::shrink_tool_outputs(&messages, options);
            js::object(vec![
                ("messages", Value::Array(result.messages)),
                ("changed", Value::Bool(result.changed)),
            ])
        }
        "collectOldToolOutputs" => {
            let messages = messages_arg(&args[0]);
            let options = args.get(1).and_then(Value::as_object);
            let keep = options
                .and_then(|map| map.get("keepRecentUnits"))
                .and_then(Value::as_u64)
                .map(|value| value as usize);
            let min_chars = options
                .and_then(|map| map.get("minChars"))
                .and_then(Value::as_u64)
                .map(|value| value as usize);
            Value::Array(
                meow_context::collect_old_tool_outputs(&messages, keep, min_chars)
                    .into_iter()
                    .map(|output| {
                        js::object(vec![
                            ("callId", Value::String(output.call_id)),
                            ("tool", Value::String(output.tool)),
                            ("content", Value::String(output.content)),
                        ])
                    })
                    .collect(),
            )
        }
        "diffPrefix" => {
            let previous = args.first().and_then(|value| {
                if value.is_null() {
                    None
                } else {
                    Some(PrefixSnapshot::from_value(value))
                }
            });
            let next = PrefixSnapshot::from_value(&args[1]);
            meow_context::diff_prefix(previous.as_ref(), &next).to_value()
        }
        "prefixChangeSegments" => {
            let diff = PrefixDiff::from_value(&args[0]);
            Value::Array(
                meow_context::prefix_change_segments(&diff)
                    .into_iter()
                    .map(Value::String)
                    .collect(),
            )
        }
        "extractCompactionSummary" => {
            Value::String(meow_context::extract_compaction_summary(text_arg(&args[0])))
        }
        "buildCompactionInstruction" => Value::String(meow_context::build_compaction_instruction(
            args[0].as_bool().unwrap_or(false),
        )),
        "compactionSummaryMaxTokens" => {
            let provider = &args[0];
            js::number_value(meow_context::compaction_summary_max_tokens(
                provider.get("contextWindow").and_then(Value::as_f64),
                provider.get("maxTokens").and_then(Value::as_f64),
            ))
        }
        "compactionTriggerTokens" => js::number_value(meow_context::compaction_trigger_tokens(
            number_arg(args, 0),
            nullish_number_arg(args, 1),
            // 比例是默认参数而非 `??`：显式 `null` 会按 `Math.floor(window * null)` 折成 0。
            args.get(2).map(js::to_number),
        )),
        "shouldRecommendCompaction" => Value::Bool(meow_context::should_recommend_compaction(
            number_arg(args, 0),
            number_arg(args, 1),
            nullish_number_arg(args, 2),
        )),
        "COMPACTION_SYSTEM_PROMPT" => Value::String(meow_context::compaction_system_prompt()),
        "COMPACTION_INSTRUCTION" => Value::String(meow_context::compaction_instruction()),
        "sessionCompactionSummary" => {
            let input = &args[0];
            let before = messages_arg(&input["before"]);
            let summary = text_arg(&input["summary"]);
            let keep = input["keepRecentMessages"].as_u64().unwrap_or(0) as usize;
            let after = messages_arg(&input["after"]);
            Value::Array(meow_context::insert_compaction_summary(
                &before, summary, keep, &after,
            ))
        }
        other => panic!("契约里出现了未移植的导出 {other}"),
    }
}

#[test]
fn rust_matches_the_node_recording_byte_for_byte() {
    let cases = parse(CASES_JSON, "cases.json");
    let expected = parse(EXPECTED_JSON, "expected.json");
    let recorded = expected["results"]
        .as_array()
        .expect("expected.json 必须有 results");
    let list = cases["cases"].as_array().expect("cases.json 必须有 cases");
    assert!(list.len() >= MIN_CASES, "用例矩阵缩水到 {} 条", list.len());
    assert_eq!(list.len(), recorded.len(), "cases 与 results 条数不一致");

    let by_name: HashMap<&str, &Value> = list
        .iter()
        .map(|case| (case["name"].as_str().expect("用例必须有 name"), case))
        .collect();

    let mut failures = Vec::new();
    for entry in recorded {
        let name = entry["name"].as_str().expect("录制项必须有 name");
        let case = by_name
            .get(name)
            .unwrap_or_else(|| panic!("expected.json 里的 {name} 在 cases.json 里找不到"));
        let actual = js::stringify(&replay(case));
        let wanted = entry["json"].as_str().expect("录制项必须有 json 文本");
        if actual != wanted {
            failures.push(format!(
                "{name}（{}）\n  Node: {wanted}\n  Rust: {actual}",
                entry["fn"].as_str().unwrap_or("?")
            ));
        }
    }

    assert!(
        failures.is_empty(),
        "{} 条治理契约与 Node 录制不一致：\n{}",
        failures.len(),
        failures.join("\n")
    );
}

#[test]
fn recording_metadata_is_present() {
    let cases = parse(CASES_JSON, "cases.json");
    let expected = parse(EXPECTED_JSON, "expected.json");
    assert_eq!(
        cases["count"].as_u64(),
        Some(cases["cases"].as_array().unwrap().len() as u64),
        "cases.json 的 count 与实际条数不一致"
    );
    assert_eq!(
        expected["count"].as_u64(),
        Some(expected["results"].as_array().unwrap().len() as u64),
        "expected.json 的 count 与实际条数不一致"
    );
    assert!(
        expected["node"]
            .as_str()
            .is_some_and(|node| !node.is_empty()),
        "expected.json 必须记下录制时的 Node 版本"
    );
}
