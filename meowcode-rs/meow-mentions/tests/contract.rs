//! `src/agent/file-mentions.ts` 纯解析部分的契约：`meowcode-rs/fixtures/mentions/expected.json`
//! （`node scripts/rust-mentions-contract.mjs record`，79 条）。
//!
//! 录制在本机（win32）完成，所以 `mentionPathKey` / `collectAttachmentRoots` 只钉住 win32 一侧；
//! Rust 侧的平台参数是显式的，POSIX 变体由单元测试覆盖。

use std::path::{Path, PathBuf};

use meow_mentions::{
    Platform, collect_attachment_roots, collect_injected_paths, extract_attachment_paths,
    extract_file_mentions, mention_path_key, mention_token_budget, reference_label,
    strip_reference_header,
};
use serde::Deserialize;
use serde_json::Value;

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../fixtures/mentions");

#[derive(Deserialize)]
struct Table {
    cases: Vec<Case>,
}

#[derive(Deserialize)]
struct Case {
    op: String,
    #[serde(default)]
    value: Option<Value>,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    messages: Option<Vec<Value>>,
    result: Value,
}

fn number(value: &Value) -> f64 {
    value.as_f64().unwrap_or(f64::NAN)
}

#[test]
fn mention_parsing_matches_node() {
    let path = PathBuf::from(Path::new(FIXTURES)).join("expected.json");
    let table: Table = serde_json::from_str(
        &std::fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("{} 缺失（{error}）：先跑 record", path.display())),
    )
    .expect("expected.json 必须能解析");

    let mut mismatches = Vec::new();
    for (index, case) in table.cases.iter().enumerate() {
        let actual: Value = match case.op.as_str() {
            "mentionPathKey" => Value::String(mention_path_key(
                case.value.as_ref().and_then(Value::as_str).unwrap_or(""),
                Platform::Win32,
            )),
            "extractFileMentions" => Value::Array(
                extract_file_mentions(case.text.as_deref().unwrap_or(""))
                    .into_iter()
                    .map(Value::String)
                    .collect(),
            ),
            "extractAttachmentPaths" => Value::Array(
                extract_attachment_paths(case.text.as_deref().unwrap_or(""))
                    .into_iter()
                    .map(Value::String)
                    .collect(),
            ),
            "stripReferenceHeader" => {
                Value::String(strip_reference_header(case.text.as_deref().unwrap_or("")))
            }
            "referenceLabel" => Value::String(reference_label(case.text.as_deref().unwrap_or(""))),
            "collectAttachmentRoots" => {
                let messages = case.messages.clone().unwrap_or_default();
                Value::Array(
                    collect_attachment_roots(&messages, Platform::Win32)
                        .into_iter()
                        .map(Value::String)
                        .collect(),
                )
            }
            "collectInjectedPaths" => {
                let messages = case.messages.clone().unwrap_or_default();
                Value::Array(
                    collect_injected_paths(&messages)
                        .into_iter()
                        .map(Value::String)
                        .collect(),
                )
            }
            "mentionTokenBudget" => {
                let window = match case.value.as_ref() {
                    None | Some(Value::Null) => None,
                    Some(Value::String(text)) if text == "NaN" => Some(f64::NAN),
                    Some(other) => Some(number(other)),
                };
                serde_json::json!(mention_token_budget(window))
            }
            other => panic!("未知 op：{other}"),
        };

        let same = match (&case.result, &actual) {
            (Value::Number(_), Value::Number(_)) => number(&case.result) == number(&actual),
            _ => case.result == actual,
        };
        if !same {
            mismatches.push(format!(
                "#{index} {}\n    Node: {}\n    Rust: {actual}",
                case.op, case.result
            ));
        }
    }

    assert!(
        mismatches.is_empty(),
        "{} / {} 条 mention 用例与 Node 不一致（前 5 条）：\n{}",
        mismatches.len(),
        table.cases.len(),
        mismatches
            .iter()
            .take(5)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    );
}
