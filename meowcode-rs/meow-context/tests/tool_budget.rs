//! `src/agent/tool-budget.ts` 的契约：`meowcode-rs/fixtures/tool-budget/expected.json` 由
//! `node scripts/rust-tool-budget-contract.mjs record` 录制（1440 条矩阵）。
//!
//! 文本逐字节比（含 surrogate pair 边界）；数字按 f64 精确比——这里刻意不比对 JSON 文本，
//! 否则 `12` 与 `12.0` 这种写法差异会盖住真正要防的「预算算错」。

use std::path::{Path, PathBuf};

use meow_context::js::number_to_string;
use meow_context::tool_budget::{slice_head_to_tokens, slice_tail_to_tokens, truncate_to_tokens};
use serde::Deserialize;
use serde_json::Value;

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../fixtures/tool-budget");

#[derive(Deserialize)]
struct Table {
    cases: Vec<Case>,
}

#[derive(Deserialize)]
struct Case {
    op: String,
    text: String,
    budget: f64,
    #[serde(rename = "headRatio")]
    head_ratio: Option<f64>,
    result: Value,
}

fn number(value: &Value) -> f64 {
    value.as_f64().unwrap_or(f64::NAN)
}

#[test]
fn tool_budget_matches_the_node_module() {
    let path = PathBuf::from(Path::new(FIXTURES)).join("expected.json");
    let table: Table = serde_json::from_str(
        &std::fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("{} 缺失（{error}）：先跑 record", path.display())),
    )
    .expect("expected.json 必须能解析");

    let mut mismatches = Vec::new();
    for (index, case) in table.cases.iter().enumerate() {
        let actual: Value = match case.op.as_str() {
            "head" => Value::String(slice_head_to_tokens(&case.text, case.budget)),
            "tail" => Value::String(slice_tail_to_tokens(&case.text, case.budget)),
            "truncate" | "truncate-note" => {
                let note: Option<Box<dyn Fn(f64, f64) -> String>> = if case.op == "truncate-note" {
                    Some(Box::new(|omitted, total| {
                        format!(
                            "NOTE {} / {}",
                            number_to_string(omitted),
                            number_to_string(total)
                        )
                    }))
                } else {
                    None
                };
                let result =
                    truncate_to_tokens(&case.text, case.budget, case.head_ratio, note.as_deref());
                serde_json::json!({
                    "text": result.text,
                    "truncated": result.truncated,
                    "originalTokens": result.original_tokens,
                    "omittedTokens": result.omitted_tokens,
                })
            }
            other => panic!("未知 op：{other}"),
        };

        let same = match (&case.result, &actual) {
            (Value::String(left), Value::String(right)) => left == right,
            (Value::Object(left), Value::Object(right)) => {
                left.get("text") == right.get("text")
                    && left.get("truncated") == right.get("truncated")
                    && number(left.get("originalTokens").unwrap_or(&Value::Null))
                        == number(right.get("originalTokens").unwrap_or(&Value::Null))
                    && number(left.get("omittedTokens").unwrap_or(&Value::Null))
                        == number(right.get("omittedTokens").unwrap_or(&Value::Null))
            }
            _ => false,
        };
        if !same {
            mismatches.push(format!(
                "#{index} {} budget={} headRatio={:?}\n    Node: {}\n    Rust: {}",
                case.op, case.budget, case.head_ratio, case.result, actual
            ));
        }
    }

    assert!(
        mismatches.is_empty(),
        "{} / {} 条 tool-budget 用例与 Node 不一致（前 5 条）：\n{}",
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
