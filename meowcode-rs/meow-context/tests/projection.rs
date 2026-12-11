//! 请求投影契约（↔ `fixtures/projection/cases.json`）。
//!
//! 48 条用例（正文 4 条 + `projection_edges.rs` 44 条）由 `scripts/rust-projection-contract.mjs record` 从 Node 的
//! `dist/agent/request-projection.js` 直接跑出来：四个常量、图片/文档保留数、
//! thinking 切点、滞回裁剪（自定义触发/目标线）、主路径组合、按协议组合、剥离与边界。
//! 这里逐条回放，比的是一整份消息数组（不做归一化）。

use std::path::Path;

use meow_context::projection::{
    ATTACHMENT_HYSTERESIS_TARGET_BYTES, ATTACHMENT_HYSTERESIS_TRIGGER_BYTES,
    KEEP_THINKING_USER_TURNS, MAX_USER_DOCUMENT_MESSAGES_IN_CONTEXT,
    MAX_USER_IMAGE_MESSAGES_IN_CONTEXT, ProjectionOptions, project_anthropic_thinking,
    project_attachments_hysteresis, project_for_main_path, project_for_request,
    project_user_documents, project_user_images, retained_thinking_boundary, strip_thinking_before,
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
    assert!(!table.cases.is_empty(), "fixture has cases");
    table.cases
}

fn messages(input: &Value) -> Vec<Value> {
    input
        .get("messages")
        .and_then(Value::as_array)
        .cloned()
        .expect("messages array")
}

/// 负数是有效入参（Node 的 `keep <= 0` 守卫是原样返回），所以按 `i64` 读。
fn optional_usize(input: &Value, key: &str) -> Option<i64> {
    input.get(key).and_then(Value::as_i64)
}

#[test]
fn constants_match_the_node_recordings() {
    let case = load()
        .into_iter()
        .find(|case| case.kind == "constants")
        .expect("constants case");
    let output = case.output.as_object().expect("constants object");
    assert_eq!(
        output
            .get("MAX_USER_IMAGE_MESSAGES_IN_CONTEXT")
            .and_then(Value::as_u64),
        Some(MAX_USER_IMAGE_MESSAGES_IN_CONTEXT as u64)
    );
    assert_eq!(
        output
            .get("MAX_USER_DOCUMENT_MESSAGES_IN_CONTEXT")
            .and_then(Value::as_u64),
        Some(MAX_USER_DOCUMENT_MESSAGES_IN_CONTEXT as u64)
    );
    assert_eq!(
        output
            .get("KEEP_THINKING_USER_TURNS")
            .and_then(Value::as_u64),
        Some(KEEP_THINKING_USER_TURNS as u64)
    );
    assert_eq!(
        output
            .get("ATTACHMENT_HYSTERESIS_TRIGGER_BYTES")
            .and_then(Value::as_u64),
        Some(ATTACHMENT_HYSTERESIS_TRIGGER_BYTES as u64)
    );
    assert_eq!(
        output
            .get("ATTACHMENT_HYSTERESIS_TARGET_BYTES")
            .and_then(Value::as_u64),
        Some(ATTACHMENT_HYSTERESIS_TARGET_BYTES as u64)
    );
}

#[test]
fn projections_match_the_node_recordings() {
    for case in load() {
        let input = &case.input;
        let actual: Value = match case.kind.as_str() {
            "images" => Value::Array(project_user_images(
                &messages(input),
                optional_usize(input, "keep"),
            )),
            "documents" => Value::Array(project_user_documents(
                &messages(input),
                optional_usize(input, "keep"),
            )),
            "thinking" => Value::Array(project_anthropic_thinking(
                &messages(input),
                optional_usize(input, "keepTurns").map(|value| value as usize),
            )),
            "hysteresis" => Value::Array(project_attachments_hysteresis(
                &messages(input),
                input.get("field").and_then(Value::as_str).expect("field"),
                optional_usize(input, "trigger").map(|value| value as usize),
                optional_usize(input, "target").map(|value| value as usize),
            )),
            "mainPath" => Value::Array(project_for_main_path(&messages(input))),
            "request" => {
                let options = input.get("options").cloned().unwrap_or(Value::Null);
                Value::Array(project_for_request(
                    &messages(input),
                    input
                        .get("provider")
                        .and_then(|provider| provider.get("protocol"))
                        .and_then(Value::as_str)
                        .unwrap_or("openai-chat-completions"),
                    ProjectionOptions {
                        keep_user_image_messages: optional_usize(&options, "keepUserImageMessages"),
                        keep_user_document_messages: optional_usize(
                            &options,
                            "keepUserDocumentMessages",
                        ),
                        keep_thinking_user_turns: optional_usize(&options, "keepThinkingUserTurns")
                            .map(|value| value as usize),
                    },
                ))
            }
            "strip" => Value::Array(strip_thinking_before(
                &messages(input),
                optional_usize(input, "keepFrom").expect("keepFrom") as usize,
            )),
            "boundary" => Value::from(retained_thinking_boundary(&messages(input))),
            _ => continue,
        };
        assert_eq!(actual, case.output, "{}", case.name);
    }
}
