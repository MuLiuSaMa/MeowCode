//! 契约边界：`fixtures/projection/cases.json` 里投影之外的几类（工具输出抽尾
//! `shrinkToolOutputs` / `collectOldToolOutputs`，↔ `src/agent/context.ts`）由这里回放。
//!
//! 为什么单独一个文件：
//! - `projection.rs` 只回放投影类 kind，抽尾类 kind 会落进它的 `_ => continue`；
//! - 抽尾要**整键删除** `images` / `documents` 并在正文末尾拼省略标注，
//!   「键的有无 + 键序 + 标注与正文的接缝」用 `Value` 相等看不出问题 ——
//!   这里统一走 `js::stringify`，按 Node 录制的序列化逐字节比。
//!
//! 录制：`node scripts/rust-projection-contract.mjs record`。

use std::collections::HashMap;
use std::path::Path;

use meow_context::{
    ProjectionOptions, ShrinkOptions, collect_old_tool_outputs, js, project_for_request,
    project_user_images, shrink_tool_outputs,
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

fn load() -> Vec<Case> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../fixtures/projection/cases.json");
    let text = std::fs::read_to_string(&path).expect("fixture is readable");
    let table: CaseTable = serde_json::from_str(&text).expect("fixture is valid JSON");
    table.cases
}

fn messages(input: &Value) -> Vec<Value> {
    input
        .get("messages")
        .and_then(Value::as_array)
        .cloned()
        .expect("messages array")
}

/// 负数也是有效入参（Node 的 `keep <= 0` 守卫是原样返回），所以按 `i64` 读。
fn optional_usize(input: &Value, key: &str) -> Option<i64> {
    input.get(key).and_then(Value::as_i64)
}

/// fixture 里 `spilled` 是普通对象（JSON 没有 Map），这里还原成 `callId → 路径`。
fn spilled(options: &Value) -> Option<HashMap<String, String>> {
    options
        .get("spilled")
        .and_then(Value::as_object)
        .map(|map| {
            map.iter()
                .filter_map(|(key, value)| {
                    value.as_str().map(|text| (key.clone(), text.to_owned()))
                })
                .collect::<HashMap<_, _>>()
        })
}

/// 抽尾类用例的 Rust 侧结果；`shrink` 的外形与 Node 相同（messages + changed）。
fn replay_tool_output(case: &Case) -> Value {
    let list = messages(&case.input);
    let options = case.input.get("options").cloned().unwrap_or(Value::Null);
    match case.kind.as_str() {
        "shrink" => {
            let spill = spilled(&options);
            let result = shrink_tool_outputs(
                &list,
                ShrinkOptions {
                    keep_recent_units: optional_usize(&options, "keepRecentUnits")
                        .map(|value| value as usize),
                    max_chars: optional_usize(&options, "maxChars").map(|value| value as usize),
                    spilled: spill.as_ref(),
                },
            );
            js::object(vec![
                ("messages", Value::Array(result.messages)),
                ("changed", Value::Bool(result.changed)),
            ])
        }
        "collect" => Value::Array(
            collect_old_tool_outputs(
                &list,
                optional_usize(&options, "keepRecentUnits").map(|value| value as usize),
                optional_usize(&options, "minChars").map(|value| value as usize),
            )
            .into_iter()
            .map(|output| {
                js::object(vec![
                    ("callId", Value::String(output.call_id)),
                    ("tool", Value::String(output.tool)),
                    ("content", Value::String(output.content)),
                ])
            })
            .collect(),
        ),
        other => panic!("{other} 不是抽尾用例"),
    }
}

#[test]
fn tool_output_edges_match_the_node_recording_byte_for_byte() {
    let mut failures = Vec::new();
    let mut replayed = 0usize;
    for case in load() {
        if case.kind != "shrink" && case.kind != "collect" {
            continue;
        }
        replayed += 1;
        let actual = js::stringify(&replay_tool_output(&case));
        let wanted = js::stringify(&case.output);
        if actual != wanted {
            failures.push(format!("{}\n  Node: {wanted}\n  Rust: {actual}", case.name));
        }
    }
    assert!(replayed >= 7, "抽尾边界用例缩水到 {replayed} 条");
    assert!(
        failures.is_empty(),
        "{} 条抽尾边界与 Node 录制不一致：\n{}",
        failures.len(),
        failures.join("\n")
    );
}

/// 被抽尾的工具消息：附件字段是**整键消失**而不是 `null`（Node 里是 `undefined`，
/// 序列化时丢弃；写成 `null` 会让模型看见一个空附件槽）。
#[test]
fn dropped_media_keys_disappear_from_the_serialized_message() {
    let case = load()
        .into_iter()
        .find(|case| case.name == "shrink.images-and-documents-dropped")
        .expect("shrink.images-and-documents-dropped");
    let replayed = replay_tool_output(&case);
    let tool_message = &replayed["messages"][1];
    assert!(tool_message.get("images").is_none(), "{tool_message}");
    assert!(tool_message.get("documents").is_none(), "{tool_message}");
    let content = tool_message["content"].as_str().expect("content");
    assert!(
        content.ends_with(" [1 image(s) dropped; 1 document(s) dropped]"),
        "{content}"
    );
}

/// 摘录上限只约束「标注之外的正文」：标注自身也吃预算，所以上限不是硬保证。
/// - 正文 1270 / 上限 300：头 165 + 尾 105 + 标注 30，结果**正好** 300；
/// - 正文 400 / 上限 200：标注比余量长，结果 209 越过 200（`Math.max(64, ...)` 的下限）。
///
/// 两条都是 Node 的真实行为，钉住它们是为了让「抽尾后总长 ≤ 上限」这种直觉不要被当成契约。
#[test]
fn excerpt_budget_excludes_the_ellipsis_marker() {
    let cases = load();
    let capped = cases
        .iter()
        .find(|case| case.name == "shrink.excerpt-lands-exactly-on-cap")
        .expect("shrink.excerpt-lands-exactly-on-cap");
    let content = replay_tool_output(capped)["messages"][1]["content"]
        .as_str()
        .expect("content")
        .to_owned();
    assert_eq!(js::utf16_len(&content), 300, "{content}");

    let overflowing = cases
        .iter()
        .find(|case| case.name == "shrink.marker-pushes-past-cap")
        .expect("shrink.marker-pushes-past-cap");
    let content = replay_tool_output(overflowing)["messages"][1]["content"]
        .as_str()
        .expect("content")
        .to_owned();
    assert!(content.contains("chars trimmed"), "{content}");
    assert!(
        js::utf16_len(&content) > 200,
        "抽尾结果 {} 不应该还在上限内",
        js::utf16_len(&content)
    );
}

/// 附件说明插在 `content` 的原位置、被投影掉的字段整键消失 —— 决定请求字节。
/// 一条消息同时带图片与文档时，说明只会拼进图片那份，`documents` 保持原样。
#[test]
fn attachment_notes_keep_the_surrounding_key_order() {
    let cases = load();
    let mixed = cases
        .iter()
        .find(|case| case.name == "images.mixed-attachments-keep-documents")
        .expect("images.mixed-attachments-keep-documents");
    let actual = Value::Array(project_user_images(
        &messages(&mixed.input),
        optional_usize(&mixed.input, "keep"),
    ));
    assert_eq!(js::stringify(&actual), js::stringify(&mixed.output));

    let stacked = cases
        .iter()
        .find(|case| case.name == "request.notes-stack-on-same-message")
        .expect("request.notes-stack-on-same-message");
    let options = stacked.input.get("options").cloned().unwrap_or(Value::Null);
    let actual = Value::Array(project_for_request(
        &messages(&stacked.input),
        stacked
            .input
            .get("provider")
            .and_then(|provider| provider.get("protocol"))
            .and_then(Value::as_str)
            .unwrap_or("openai-chat-completions"),
        ProjectionOptions {
            keep_user_image_messages: optional_usize(&options, "keepUserImageMessages"),
            keep_user_document_messages: optional_usize(&options, "keepUserDocumentMessages"),
            keep_thinking_user_turns: optional_usize(&options, "keepThinkingUserTurns")
                .map(|value| value as usize),
        },
    ));
    assert_eq!(js::stringify(&actual), js::stringify(&stacked.output));
}
