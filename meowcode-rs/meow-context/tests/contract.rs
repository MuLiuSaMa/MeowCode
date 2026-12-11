//! 契约：Rust 重放 `scripts/rust-context-contract.mjs` 录下的输入矩阵，
//! 每个函数的返回值按 JS 的 `JSON.stringify` 序列化后与 Node 的录制文本**逐字节**相等。
//!
//! - 录制：`node scripts/rust-context-contract.mjs record`
//!   → `meowcode-rs/fixtures/context/cases.json`（输入矩阵）+ `expected.json`（Node 的返回文本）；
//! - 只比 Node：`node scripts/rust-context-contract.mjs check`；
//! - 本文件比 Rust 与录制：两边任一漂移（改口径、换键序、改舍入）都会在这里炸出来。
//!
//! 为什么比「序列化后的字符串」而不是数值：这些数会进「是否压缩」
//! 「promptCacheKey 是否丢弃」「max_tokens 钳制」的判定，差 1 就改变行为；
//! 字符串比较连 `1e+21` / `-0` / `NaN → null` 这类格式差异一起锁死。

use std::collections::BTreeMap;

use meow_context::js;
use serde_json::Value;

const CASES_JSON: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../fixtures/context/cases.json"
));
const EXPECTED_JSON: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../fixtures/context/expected.json"
));

/// 录制脚本要求的最小覆盖量：矩阵缩水说明有人删了用例。
const MIN_CASES: usize = 80;

fn parse(text: &str, what: &str) -> Value {
    serde_json::from_str(text).unwrap_or_else(|error| panic!("{what} 不是合法 JSON：{error}"))
}

/// 入参按 `ToNumber` 折算；缺省（`undefined`）是 NaN，与 JS 的 `Number(undefined)` 一致。
fn number_arg(args: &[Value], index: usize) -> f64 {
    args.get(index).map(js::to_number).unwrap_or(f64::NAN)
}

/// 走「默认参数」语义的入参：只有缺省（`undefined`）才用默认值，
/// 显式 `null` 会照 `ToNumber(null) = 0` 参与运算。
fn default_number_arg(args: &[Value], index: usize) -> Option<f64> {
    args.get(index).map(js::to_number)
}

/// 走 `??`（nullish）语义的入参：缺省与 `null` 都用默认值。
fn nullish_number_arg(args: &[Value], index: usize) -> Option<f64> {
    match args.get(index) {
        None | Some(Value::Null) => None,
        Some(value) => Some(js::to_number(value)),
    }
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

/// 锚点入参：`anchor &&` 真值判断 + `Number.isFinite` 的类型检查都在这里收口。
fn anchor_arg(args: &[Value], index: usize) -> Option<meow_context::ContextUsageAnchor> {
    let value = args.get(index)?;
    if !js::truthy(value) {
        return None;
    }
    meow_context::ContextUsageAnchor::from_value(value)
}

fn constant_value(name: &str) -> Value {
    match name {
        "COMPACTION_WARNING_RATIO" => js::number_value(meow_context::COMPACTION_WARNING_RATIO),
        "COMPACTION_OUTPUT_RESERVE_CAP" => {
            js::number_value(meow_context::COMPACTION_OUTPUT_RESERVE_CAP)
        }
        "COMPACTION_RESERVE_SHARE" => js::number_value(meow_context::COMPACTION_RESERVE_SHARE),
        "COMPACTION_RESERVE_MIN_TOKENS" => {
            js::number_value(meow_context::COMPACTION_RESERVE_MIN_TOKENS)
        }
        "SHRINK_KEEP_RECENT_UNITS" => {
            js::number_value(meow_context::SHRINK_KEEP_RECENT_UNITS as f64)
        }
        "SHRINK_MAX_CHARS" => js::number_value(meow_context::SHRINK_MAX_CHARS as f64),
        other => panic!("契约里出现了未移植的常量 {other}"),
    }
}

fn replay(case: &Value) -> Value {
    let function = case["fn"].as_str().expect("用例必须有 fn");
    let args = case["args"].as_array().expect("用例必须有 args 数组");
    match function {
        "estimateTokens" => js::number_value(meow_context::estimate_tokens(
            text_arg(&args[0]),
            default_number_arg(args, 1),
        )),
        "estimateJsonTokens" => js::number_value(meow_context::estimate_json_tokens(&args[0])),
        "estimateDocumentTokens" => {
            js::number_value(meow_context::estimate_document_tokens(&args[0]))
        }
        "PromptTooLargeError" => {
            let error = meow_context::PromptTooLargeError::new(
                number_arg(args, 0),
                number_arg(args, 1),
                number_arg(args, 2),
            );
            js::object(vec![
                ("name", Value::String(error.name().to_owned())),
                ("message", Value::String(error.message())),
                ("inputTokens", js::number_value(error.input_tokens)),
                ("outputTokens", js::number_value(error.output_tokens)),
                ("contextWindow", js::number_value(error.context_window)),
            ])
        }
        "estimateMessageTokens" => {
            js::number_value(meow_context::estimate_message_tokens(&args[0]))
        }
        "estimateMessagesTokens" => js::number_value(meow_context::estimate_messages_tokens(
            &messages_arg(&args[0]),
        )),
        "breakdownMessages" => {
            meow_context::breakdown_messages(&messages_arg(&args[0]), default_number_arg(args, 1))
                .to_value()
        }
        "estimateToolDefinitionsTokens" => {
            js::number_value(meow_context::estimate_tool_definitions_tokens(&args[0]))
        }
        "clampOutputTokens" => js::number_value(meow_context::clamp_output_tokens(
            &args[0],
            number_arg(args, 1),
            nullish_number_arg(args, 2),
        )),
        "estimateRequestInputTokens" => {
            js::number_value(meow_context::estimate_request_input_tokens(
                &messages_arg(&args[0]),
                anchor_arg(args, 1).as_ref(),
                number_arg(args, 2),
            ))
        }
        "estimateContextTokens" => meow_context::estimate_context_tokens(
            &messages_arg(&args[0]),
            anchor_arg(args, 1).as_ref(),
        )
        .to_value(),
        "compactionTriggerTokens" => js::number_value(meow_context::compaction_trigger_tokens(
            number_arg(args, 0),
            nullish_number_arg(args, 1),
            default_number_arg(args, 2),
        )),
        "shouldRecommendCompaction" => Value::Bool(meow_context::should_recommend_compaction(
            number_arg(args, 0),
            number_arg(args, 1),
            nullish_number_arg(args, 2),
        )),
        "repairToolPairs" => Value::Array(meow_context::repair_tool_pairs(&messages_arg(&args[0]))),
        "isCompactionCarrier" => Value::Bool(meow_context::is_compaction_carrier(&args[0])),
        "isInjectedUserMessage" => Value::Bool(meow_context::is_injected_user_message(&args[0])),
        "buildMessageUnits" => Value::Array(
            meow_context::build_message_units(&messages_arg(&args[0]))
                .into_iter()
                .map(Value::Array)
                .collect(),
        ),
        "constant" => constant_value(text_arg(&args[0])),
        other => panic!("契约里出现了未移植的导出 {other}"),
    }
}

#[test]
fn every_recorded_case_replays_to_the_same_json() {
    let cases = parse(CASES_JSON, "cases.json");
    let expected = parse(EXPECTED_JSON, "expected.json");
    let recorded = expected["results"]
        .as_array()
        .expect("expected.json 必须有 results 数组");

    let by_name: BTreeMap<&str, &Value> = cases["cases"]
        .as_array()
        .expect("cases.json 必须有 cases 数组")
        .iter()
        .map(|case| (case["name"].as_str().expect("用例必须有 name"), case))
        .collect();

    assert!(
        recorded.len() >= MIN_CASES,
        "契约矩阵只有 {} 条，少于要求的 {MIN_CASES} 条",
        recorded.len()
    );
    assert_eq!(
        by_name.len(),
        recorded.len(),
        "cases.json 与 expected.json 的条数不一致：录制脚本漏跑或漏写"
    );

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
        "{} 条契约用例与 Node 录制不一致：\n{}",
        failures.len(),
        failures.join("\n")
    );
}

#[test]
fn recording_metadata_is_present() {
    let expected = parse(EXPECTED_JSON, "expected.json");
    assert_eq!(
        expected["count"].as_u64(),
        Some(expected["results"].as_array().unwrap().len() as u64),
        "expected.json 的 count 与实际条数不一致"
    );
    // toLocaleString 的分组规则随 ICU 默认 locale 变；换 locale 录制时这里先给出线索。
    assert!(
        expected["locale"]
            .as_str()
            .is_some_and(|locale| !locale.is_empty()),
        "expected.json 必须记下录制时的 locale"
    );
}
