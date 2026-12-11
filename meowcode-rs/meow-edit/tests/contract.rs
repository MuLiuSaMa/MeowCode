//! 读文件切片与 diff 渲染的契约：`meowcode-rs/fixtures/edit/expected.json`
//! （`node scripts/rust-edit-contract.mjs record`，3907 条）。
//!
//! 文本逐字节比；数字按 f64 精确比（切片器里的 `shown` / `total` / `lastLine` 与 diff 的增删行数
//! 都是整数，但走 f64 才能和 Node 的数值口径一一对应）。

use std::path::{Path, PathBuf};

use meow_edit::{SliceOptions, count_diff_stats, render_change_snippet, render_diff};
use serde::Deserialize;
use serde_json::Value;

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../fixtures/edit");

#[derive(Deserialize)]
struct Table {
    contents: Vec<String>,
    pairs: Vec<Pair>,
    diffs: Vec<String>,
    cases: Vec<Case>,
}

#[derive(Deserialize)]
struct Pair {
    target: String,
    before: String,
    after: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Case {
    op: String,
    #[serde(default)]
    content_index: Option<usize>,
    #[serde(default)]
    diff_index: Option<usize>,
    #[serde(default)]
    pair_index: Option<usize>,
    #[serde(default)]
    budget: Option<f64>,
    #[serde(default)]
    start: Option<f64>,
    #[serde(default)]
    max_lines: Option<f64>,
    #[serde(default)]
    omit_notes: bool,
    #[serde(default)]
    cost: Option<String>,
    /// `undefined`（无 diff）在 JSON 里会被整个省略
    #[serde(default)]
    result: Option<Value>,
}

fn number(value: &Value) -> f64 {
    value.as_f64().unwrap_or(f64::NAN)
}

fn utf16_len(text: &str) -> f64 {
    text.encode_utf16().count() as f64
}

#[test]
fn slicing_and_diff_rendering_match_node() {
    let path = PathBuf::from(Path::new(FIXTURES)).join("expected.json");
    let table: Table = serde_json::from_str(
        &std::fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("{} 缺失（{error}）：先跑 record", path.display())),
    )
    .expect("expected.json 必须能解析");

    let quarter = |text: &str| (utf16_len(text) / 4.0).ceil();
    let one = |_text: &str| 1.0;
    let tokens = |text: &str| meow_context::estimate_tokens(text, None);

    let mut mismatches = Vec::new();
    for (index, case) in table.cases.iter().enumerate() {
        let actual: Value = match case.op.as_str() {
            "slice" => {
                let content = &table.contents[case.content_index.expect("contentIndex")];
                let cost: Option<&dyn Fn(&str) -> f64> = match case.cost.as_deref() {
                    Some("quarter") => Some(&quarter),
                    Some("one") => Some(&one),
                    Some("tokens") => Some(&tokens),
                    _ => None,
                };
                let options = SliceOptions {
                    budget: case.budget.unwrap_or(0.0),
                    cost,
                    start: case.start,
                    max_lines: case.max_lines,
                    omit_notes: case.omit_notes,
                };
                let result = meow_edit::slice_lines_for_model(content, &options);
                serde_json::json!({
                    "text": result.text,
                    "shown": result.shown,
                    "total": result.total,
                    "lastLine": result.last_line,
                })
            }
            "countDiffStats" => {
                let diff = &table.diffs[case.diff_index.expect("diffIndex")];
                let stats = count_diff_stats(diff);
                serde_json::json!({ "added": stats.added, "removed": stats.removed })
            }
            "renderDiff" => {
                let pair = &table.pairs[case.pair_index.expect("pairIndex")];
                match render_diff(&pair.target, &pair.before, &pair.after) {
                    Some(text) => Value::String(text),
                    None => Value::Null,
                }
            }
            "renderChangeSnippet" => {
                let pair = &table.pairs[case.pair_index.expect("pairIndex")];
                let max_lines = case.max_lines.map(|value| value as usize).unwrap_or(24);
                match render_change_snippet(&pair.target, &pair.before, &pair.after, max_lines) {
                    Some(text) => Value::String(text),
                    None => Value::Null,
                }
            }
            other => panic!("未知 op：{other}"),
        };

        let expected = case.result.as_ref().unwrap_or(&Value::Null);
        let same = match (expected, &actual) {
            (Value::Object(left), Value::Object(right)) => {
                left.iter()
                    .all(|(key, value)| match (value, right.get(key)) {
                        (Value::String(a), Some(Value::String(b))) => a == b,
                        (Value::Number(_), Some(other)) => number(value) == number(other),
                        _ => false,
                    })
            }
            (Value::Null, Value::Null) => true,
            (Value::String(left), Value::String(right)) => left == right,
            _ => false,
        };
        if !same {
            mismatches.push(format!(
                "#{index} {}\n    Node: {}\n    Rust: {actual}",
                case.op, expected
            ));
        }
    }

    assert!(
        mismatches.is_empty(),
        "{} / {} 条 edit 用例与 Node 不一致（前 5 条）：\n{}",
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
