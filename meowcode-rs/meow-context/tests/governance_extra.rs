//! 契约：Rust 重放 `scripts/rust-context-contract.mjs` 录下的第三批输入矩阵
//! （`fixtures/context/governance_extra/`），输出按 JS 的 `JSON.stringify` 序列化后与
//! Node 录制文本**逐字节**相等。
//!
//! 覆盖三块：
//! - 摘要降级梯：`summaryBudget` / `collapseOldToolOutputs` / `keepConversationText` /
//!   `dropOldestUntilFit` / `fitSummaryInput`（`dist/agent/compaction.js` 的私有函数，
//!   录制脚本用「追加导出」的探针拿到，逻辑不重写）
//! - 摘要请求拼装：复用前缀的 `system + 对话 + 末尾指令`、专用回退路径
//!   （`COMPACTION_SYSTEM_PROMPT + fitSummaryInput`），以及工具纪要请求的前处理
//!   （挑选 / items 文本 / 回复解析）
//! - sha1 前缀指纹：`fingerprintTools` / 16 位截断 / `tools|sha1(system.join(换行))`
//!   key，以及与 `diffPrefix` / `prefixChangeSegments` 的组合
//!
//! 录制：`node scripts/rust-context-contract.mjs record`；只比 Node：
//! `node scripts/rust-context-contract.mjs check`。

use std::collections::HashMap;

use meow_context::js;
use meow_context::{PrefixSnapshot, ToolOutputRef};
use serde_json::Value;

const CASES_JSON: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../fixtures/context/governance_extra/cases.json"
));
const EXPECTED_JSON: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../fixtures/context/governance_extra/expected.json"
));

/// 录制脚本要求的最小覆盖量：矩阵缩水说明有人删了用例。
const MIN_CASES: usize = 50;

fn parse(text: &str, what: &str) -> Value {
    serde_json::from_str(text).unwrap_or_else(|error| panic!("{what} 不是合法 JSON：{error}"))
}

fn messages_arg(value: &Value) -> Vec<Value> {
    value
        .as_array()
        .unwrap_or_else(|| panic!("messages 入参必须是数组：{value}"))
        .clone()
}

fn number_arg(args: &[Value], index: usize) -> f64 {
    js::to_number(
        args.get(index)
            .unwrap_or_else(|| panic!("缺少第 {index} 个入参")),
    )
}

/// `provider.contextWindow ?? 48_000`。
fn provider_window(provider: &Value) -> f64 {
    provider
        .get("contextWindow")
        .and_then(Value::as_f64)
        .unwrap_or(48_000.0)
}

fn provider_max_tokens(provider: &Value) -> Option<f64> {
    provider.get("maxTokens").and_then(Value::as_f64)
}

/// 工具定义里的 `function` 对象；缺省时按空对象处理（Node 会在这里抛 TypeError）。
fn tool_function(tool: &Value) -> &Value {
    tool.get("function").unwrap_or(&Value::Null)
}

fn tool_name(tool: &Value) -> String {
    tool_function(tool)
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

/// 前缀快照的 sha1 部分（↔ `fingerprintSnapshot`）。
///
/// 键序必须与 Node 的对象字面量一致：`{ tools, system, toolNames, toolHashes, key }`。
fn fingerprint_snapshot(spec: &Value) -> Value {
    let tools = spec["tools"].as_array().cloned().unwrap_or_default();
    let system_texts: Vec<String> = spec["systemTexts"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .map(|item| item.as_str().unwrap_or_default().to_owned())
                .collect()
        })
        .unwrap_or_default();
    let fingerprint = meow_context::fingerprint_tools(&tools);
    js::object(vec![
        ("tools", Value::String(fingerprint.clone())),
        (
            "system",
            Value::Array(
                system_texts
                    .iter()
                    .map(|text| Value::String(meow_context::prefix_hash(text)))
                    .collect(),
            ),
        ),
        (
            "toolNames",
            Value::Array(
                tools
                    .iter()
                    .map(|tool| Value::String(tool_name(tool)))
                    .collect(),
            ),
        ),
        (
            "toolHashes",
            Value::Array(
                tools
                    .iter()
                    .map(|tool| {
                        Value::String(meow_context::prefix_hash(&js::stringify(tool_function(
                            tool,
                        ))))
                    })
                    .collect(),
            ),
        ),
        (
            "key",
            Value::String(meow_context::prefix_request_key(
                &fingerprint,
                &system_texts,
            )),
        ),
    ])
}

fn summary_request_messages(input: &Value) -> Vec<Value> {
    let system_messages = input
        .get("systemMessages")
        .and_then(Value::as_array)
        .map(Vec::as_slice);
    meow_context::build_summary_request_messages(
        system_messages,
        &messages_arg(&input["messages"]),
        input
            .get("neutralizePersona")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    )
}

/// `createCompactionSummary` 的专用回退路径：
/// `[{ role: "system", content: COMPACTION_SYSTEM_PROMPT }, ...fitSummaryInput(对话)]`。
fn summary_fallback_messages(input: &Value) -> Vec<Value> {
    let provider = &input["provider"];
    let window = provider_window(provider);
    let max_tokens = meow_context::compaction_summary_max_tokens(
        provider.get("contextWindow").and_then(Value::as_f64),
        provider_max_tokens(provider),
    );
    let conversation: Vec<Value> = messages_arg(&input["messages"])
        .into_iter()
        .filter(|message| message["role"] != Value::String("system".to_owned()))
        .collect();
    let mut messages = vec![js::object(vec![
        ("role", Value::String("system".to_owned())),
        (
            "content",
            Value::String(meow_context::compaction_system_prompt()),
        ),
    ])];
    messages.extend(meow_context::fit_summary_input(
        &conversation,
        window,
        max_tokens,
    ));
    messages
}

/// `summarizeToolOutputs` 的前处理 + 回复解析。
fn tool_digest_request(input: &Value) -> Value {
    let provider = &input["provider"];
    let outputs: Vec<ToolOutputRef> = input["outputs"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .map(|item| ToolOutputRef {
                    call_id: item["callId"].as_str().unwrap_or_default().to_owned(),
                    tool: item["tool"].as_str().unwrap_or_default().to_owned(),
                    content: item["content"].as_str().unwrap_or_default().to_owned(),
                })
                .collect()
        })
        .unwrap_or_default();
    let selected = meow_context::select_tool_digest_outputs(
        &outputs,
        provider.get("contextWindow").and_then(Value::as_f64),
    );
    let call_ids: Vec<String> = outputs
        .iter()
        .map(|output| output.call_id.clone())
        .collect();
    let digests =
        meow_context::parse_tool_digests(input["reply"].as_str().unwrap_or_default(), &call_ids);
    let (messages, max_tokens) = if selected.is_empty() {
        (Vec::new(), Value::Null)
    } else {
        (
            vec![
                js::object(vec![
                    ("role", Value::String("system".to_owned())),
                    (
                        "content",
                        Value::String(meow_context::TOOL_DIGEST_SYSTEM_PROMPT.to_owned()),
                    ),
                ]),
                js::object(vec![
                    ("role", Value::String("user".to_owned())),
                    (
                        "content",
                        Value::String(meow_context::build_tool_digest_items(&selected)),
                    ),
                ]),
            ],
            js::number_value(meow_context::tool_digest_max_tokens(provider_max_tokens(
                provider,
            ))),
        )
    };
    js::object(vec![
        (
            "requested",
            js::number_value(if selected.is_empty() { 0.0 } else { 1.0 }),
        ),
        ("messages", Value::Array(messages)),
        ("maxTokens", max_tokens),
        (
            "digests",
            Value::Array(
                digests
                    .into_iter()
                    .map(|(id, digest)| {
                        Value::Array(vec![Value::String(id), Value::String(digest)])
                    })
                    .collect(),
            ),
        ),
    ])
}

fn replay(case: &Value) -> Value {
    let function = case["fn"].as_str().expect("用例必须有 fn");
    let args = case["args"].as_array().expect("用例必须有 args 数组");
    match function {
        "summaryBudget" => js::number_value(meow_context::summary_budget(
            number_arg(args, 0),
            number_arg(args, 1),
        )),
        "collapseOldToolOutputs" => Value::Array(meow_context::collapse_old_tool_outputs(
            &messages_arg(&args[0]),
        )),
        "keepConversationText" => Value::Array(meow_context::keep_conversation_text(
            &messages_arg(&args[0]),
        )),
        "dropOldestUntilFit" => Value::Array(meow_context::drop_oldest_until_fit(
            &messages_arg(&args[0]),
            number_arg(args, 1),
        )),
        "fitSummaryInput" => Value::Array(meow_context::fit_summary_input(
            &messages_arg(&args[0]),
            number_arg(args, 1),
            number_arg(args, 2),
        )),
        "buildSummaryRequestMessages" => Value::Array(summary_request_messages(&args[0])),
        "summaryFallbackRequest" => Value::Array(summary_fallback_messages(&args[0])),
        "toolDigestRequest" => tool_digest_request(&args[0]),
        "prefixFingerprint" => {
            let snapshot = fingerprint_snapshot(&args[0]);
            let mut entries: Vec<(&str, Value)> = Vec::new();
            for key in ["tools", "system", "toolHashes", "key"] {
                entries.push((key, snapshot[key].clone()));
            }
            js::object(entries)
        }
        "prefixFingerprintDiff" => {
            let previous = fingerprint_snapshot(&args[0]["before"]);
            let next = fingerprint_snapshot(&args[0]["after"]);
            let diff = meow_context::diff_prefix(
                Some(&PrefixSnapshot::from_value(&previous)),
                &PrefixSnapshot::from_value(&next),
            );
            js::object(vec![
                ("previous", previous),
                ("next", next),
                ("diff", diff.to_value()),
                (
                    "segments",
                    Value::Array(
                        meow_context::prefix_change_segments(&diff)
                            .into_iter()
                            .map(Value::String)
                            .collect(),
                    ),
                ),
            ])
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
        "{} 条降级梯 / 摘要拼装 / sha1 契约与 Node 录制不一致：\n{}",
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

/// 降级梯的每一档都要在矩阵里各出现一次：只有「条数」能把矩阵缩水挡住一半，
/// 这一条把「四级都被覆盖到」也钉住 —— 少了任何一档，说明用例被换掉了。
#[test]
fn the_ladder_covers_every_degradation_level() {
    let cases = parse(CASES_JSON, "cases.json");
    let names: Vec<&str> = cases["cases"]
        .as_array()
        .expect("cases.json 必须有 cases")
        .iter()
        .map(|case| case["name"].as_str().expect("用例必须有 name"))
        .collect();
    for required in [
        "fit.no-degradation.exact-budget",
        "fit.no-degradation.one-token-over",
        "fit.l1.trim-only",
        "fit.l2.collapse-tool-outputs",
        "fit.l3.keep-conversation-text",
        "fit.l4.drop-oldest",
        "fit.l4.still-over",
        "summary.request.system-prefix",
        "summary.request.neutralize",
        "summary.fallback.ladder",
        "digest.budget-skip",
        "digest.long-digest-cap",
        "prefix.diff.sha1.system-changed",
        "prefix.diff.sha1.tool-rewritten",
    ] {
        assert!(names.contains(&required), "矩阵里缺少边界用例 {required}");
    }
}
