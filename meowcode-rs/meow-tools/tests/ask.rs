//! `src/agent/ask-questions.ts` 的契约：`meowcode-rs/fixtures/ask/expected.json`
//! （`node scripts/rust-ask-contract.mjs record`，432 条）。
//!
//! 这套归一化存在的理由就是「绝不出现 `[object Object]`」，所以字符串逐字节比。

use std::path::{Path, PathBuf};

use meow_tools::ask::{ask_option_description, ask_option_label, normalize_ask_questions};
use serde::Deserialize;
use serde_json::Value;

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../fixtures/ask");

#[derive(Deserialize)]
struct Table {
    cases: Vec<Case>,
}

#[derive(Deserialize)]
struct Case {
    op: String,
    #[serde(default)]
    raw: Option<Value>,
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    input: Option<Value>,
    result: Value,
}

#[test]
fn ask_question_normalization_matches_node() {
    let path = PathBuf::from(Path::new(FIXTURES)).join("expected.json");
    let table: Table = serde_json::from_str(
        &std::fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("{} 缺失（{error}）：先跑 record", path.display())),
    )
    .expect("expected.json 必须能解析");

    let mut mismatches = Vec::new();
    for (index, case) in table.cases.iter().enumerate() {
        let raw = case.raw.clone().unwrap_or(Value::Null);
        let actual: Value = match case.op.as_str() {
            "askOptionLabel" => Value::String(ask_option_label(&raw, case.limit.unwrap_or(120))),
            "askOptionDescription" => {
                Value::String(ask_option_description(&raw, case.limit.unwrap_or(200)))
            }
            "normalizeAskQuestions" => {
                let input = case.input.clone().unwrap_or(Value::Null);
                Value::Array(normalize_ask_questions(&input))
            }
            other => panic!("未知 op：{other}"),
        };
        if actual != case.result {
            mismatches.push(format!(
                "#{index} {}\n    Node: {}\n    Rust: {actual}",
                case.op, case.result
            ));
        }
    }

    assert!(
        mismatches.is_empty(),
        "{} / {} 条 ask 用例与 Node 不一致（前 5 条）：\n{}",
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
