//! 契约重放：`meowcode-rs/fixtures/workflow/` 的每一步都由 Node 录制
//! （`node scripts/rust-workflow-contract.mjs record`），这里重放并比对
//! `JSON.stringify` 的**原文**——返回值与状态视图的键序本身也是契约。
//!
//! - `expectJson` / `viewJson`：Node 侧 `JSON.stringify` 的逐字节输出，Rust 用
//!   `serde_json::to_string` 对齐；
//! - `expect` / `view`：同一串字节的可读副本，额外做一次结构相等检查，
//!   防止录制脚本把「字节」和「可读值」写歪；
//! - 每一步之后的状态（lane / 门禁 / 关账者 / 修复计数 / frontier / snapshot / getter）
//!   都录在 `view` 里，失败/跳过/重入迁移逐帧对照。

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use meow_store::harness_document::builtin_seed;
use meow_workflow::{
    ChildGateInput, ChildResult, DEFAULT_MAX_REPAIRS, GOVERNANCE_GATED_TOOLS, MAIN_LANE_ID,
    WorkflowOptions, WorkflowRuntime,
};
use serde::Deserialize;
use serde_json::{Map, Value};

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../fixtures/workflow");
/// `scripts/rust-workflow-contract.mjs` 的 `EXPECTED_CASE_COUNT`。
const EXPECTED_CASE_COUNT: usize = 19;

#[derive(Deserialize)]
struct Case {
    name: String,
    harness: Harness,
    #[serde(default, rename = "maxRepairs")]
    max_repairs: Option<i64>,
    steps: Vec<Step>,
}

#[derive(Debug, PartialEq, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
enum Harness {
    Default,
    Builtin { profile: String },
    Document { document: Value },
}

#[derive(Deserialize)]
struct Step {
    op: String,
    #[serde(default)]
    input: Option<Value>,
}

#[derive(Deserialize)]
struct Recording {
    name: String,
    harness: Harness,
    #[serde(default, rename = "maxRepairs")]
    max_repairs: Option<i64>,
    steps: Vec<RecordedStep>,
}

#[derive(Deserialize)]
struct RecordedStep {
    op: String,
    input: Value,
    expect: Value,
    #[serde(rename = "expectJson")]
    expect_json: String,
    view: Value,
    #[serde(rename = "viewJson")]
    view_json: String,
}

#[derive(Deserialize)]
struct Constants {
    #[serde(rename = "mainLaneId")]
    main_lane_id: String,
    #[serde(rename = "defaultMaxRepairs")]
    default_max_repairs: u32,
    #[serde(rename = "gatedTools")]
    gated_tools: Vec<String>,
}

fn fixtures_dir() -> PathBuf {
    Path::new(FIXTURES).to_path_buf()
}

fn read_json(path: &Path) -> Value {
    let text = std::fs::read_to_string(path)
        .unwrap_or_else(|error| panic!("{} must be readable: {error}", path.display()));
    serde_json::from_str(&text)
        .unwrap_or_else(|error| panic!("{} must be valid JSON: {error}", path.display()))
}

fn build_runtime(case: &Case) -> WorkflowRuntime {
    let harness = match &case.harness {
        Harness::Default => None,
        Harness::Builtin { profile } => Some(builtin_seed(profile)),
        Harness::Document { document } => Some(document.clone()),
    };
    WorkflowRuntime::new(WorkflowOptions {
        max_repairs: case.max_repairs,
        harness,
    })
}

fn optional_string(value: Option<&str>) -> Value {
    value.map_or(Value::Null, |text| Value::String(text.to_owned()))
}

/// 与录制脚本的 `view()` 同构：每步之后的全部可观察状态。
fn view(runtime: &WorkflowRuntime) -> Value {
    let mut map = Map::new();
    map.insert(
        "needsAdmission".to_owned(),
        Value::Bool(runtime.needs_admission()),
    );
    map.insert("active".to_owned(), Value::Bool(runtime.active()));
    map.insert("stalled".to_owned(), Value::Bool(runtime.stalled()));
    map.insert(
        "shouldContinue".to_owned(),
        Value::Bool(runtime.should_continue()),
    );
    map.insert(
        "rootAgentTools".to_owned(),
        match runtime.root_agent_tools() {
            Some(tools) => Value::Array(tools.iter().cloned().map(Value::String).collect()),
            None => Value::Null,
        },
    );
    map.insert(
        "rootAgentPrompt".to_owned(),
        optional_string(runtime.root_agent_prompt()),
    );
    map.insert(
        "frontier".to_owned(),
        optional_string(runtime.frontier().as_deref()),
    );
    map.insert(
        "state".to_owned(),
        runtime.state().map_or(Value::Null, |run| run.to_json()),
    );
    map.insert(
        "snapshot".to_owned(),
        runtime
            .snapshot()
            .map_or(Value::Null, |shot| shot.to_json()),
    );
    Value::Object(map)
}

fn run_step(runtime: &mut WorkflowRuntime, step: &Step) -> Value {
    match step.op.as_str() {
        "admit" => {
            let input = step.input.clone().unwrap_or(Value::Null);
            runtime.admit(&input).to_json()
        }
        "gate" => {
            let input = step
                .input
                .as_ref()
                .unwrap_or_else(|| panic!("gate steps must have input"));
            let lane_id = input
                .get("laneId")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            let role = input
                .get("role")
                .and_then(Value::as_str)
                .expect("gate input needs a role")
                .to_owned();
            let agent_id = input
                .get("agentId")
                .and_then(Value::as_str)
                .expect("gate input needs an agentId")
                .to_owned();
            let child_result: ChildResult =
                serde_json::from_value(input.get("childResult").cloned().expect("childResult"))
                    .expect("childResult must match the ChildResult contract");
            runtime
                .apply_child_gate(ChildGateInput {
                    lane_id,
                    role,
                    agent_id,
                    child_result,
                })
                .to_json()
        }
        "root-mutation" => {
            let path = step
                .input
                .as_ref()
                .and_then(|input| input.get("path"))
                .and_then(Value::as_str)
                .expect("root-mutation input needs a path");
            match runtime.note_root_mutation(path) {
                Some(message) => Value::String(message),
                None => Value::Null,
            }
        }
        "set-harness" => {
            let document = step
                .input
                .as_ref()
                .and_then(|input| input.get("document"))
                .cloned()
                .unwrap_or(Value::Null);
            Value::Bool(runtime.set_harness(&document))
        }
        "reset" => {
            runtime.reset();
            Value::Null
        }
        "role-override" => {
            let name = step
                .input
                .as_ref()
                .and_then(|input| input.get("name"))
                .and_then(Value::as_str)
                .expect("role-override input needs a name");
            match runtime.role_override(name) {
                Some(override_value) => override_value.to_json(),
                None => Value::Null,
            }
        }
        other => panic!("unknown op \"{other}\""),
    }
}

fn assert_json(name: &str, index: usize, op: &str, field: &str, actual: &Value, expected: &Value) {
    let actual_bytes = serde_json::to_string(actual).expect("actual value must serialize");
    let expected_bytes = serde_json::to_string(expected).expect("expected value must serialize");
    assert_eq!(
        actual_bytes, expected_bytes,
        "{name} step {index} ({op}) {field}: JSON text differs"
    );
}

#[test]
fn every_recorded_case_replays_byte_for_byte() {
    let cases: Vec<Case> =
        serde_json::from_value(read_json(&fixtures_dir().join("cases.json"))).expect("cases.json");
    assert_eq!(
        cases.len(),
        EXPECTED_CASE_COUNT,
        "case table and recorder disagree on coverage"
    );

    let recorded_names: BTreeSet<String> = std::fs::read_dir(fixtures_dir().join("node"))
        .expect("node/ must exist")
        .map(|entry| entry.expect("readable dir entry").file_name())
        .filter_map(|name| {
            let name = name.to_string_lossy().into_owned();
            name.strip_suffix(".json").map(ToOwned::to_owned)
        })
        .collect();
    let case_names: BTreeSet<String> = cases.iter().map(|case| case.name.clone()).collect();
    assert_eq!(
        recorded_names, case_names,
        "node/ recordings must match the case table exactly"
    );

    for case in &cases {
        let recording: Recording = serde_json::from_value(read_json(
            &fixtures_dir()
                .join("node")
                .join(format!("{}.json", case.name)),
        ))
        .expect("recording");
        assert_eq!(recording.name, case.name);
        assert_eq!(recording.harness, case.harness);
        assert_eq!(recording.max_repairs, case.max_repairs);
        assert_eq!(
            recording.steps.len(),
            case.steps.len(),
            "{}: step count",
            case.name
        );

        let mut runtime = build_runtime(case);
        for (index, (step, recorded)) in case.steps.iter().zip(&recording.steps).enumerate() {
            assert_eq!(recorded.op, step.op, "{} step {index}: op", case.name);
            assert_eq!(
                recorded.input,
                step.input.clone().unwrap_or(Value::Null),
                "{} step {index}: recorded input",
                case.name
            );
            let actual = run_step(&mut runtime, step);
            let expected: Value =
                serde_json::from_str(&recorded.expect_json).expect("expectJson must parse");
            assert_eq!(
                expected, recorded.expect,
                "{} step {index}: readable expect mirror",
                case.name
            );
            assert_eq!(
                serde_json::to_string(&actual).expect("serialize"),
                recorded.expect_json,
                "{} step {index} ({}): return value bytes",
                case.name,
                step.op
            );
            assert_json(
                &case.name,
                index,
                &step.op,
                "return value",
                &actual,
                &recorded.expect,
            );

            let actual_view = view(&runtime);
            let expected_view: Value =
                serde_json::from_str(&recorded.view_json).expect("viewJson must parse");
            assert_eq!(
                expected_view, recorded.view,
                "{} step {index}: readable view mirror",
                case.name
            );
            assert_eq!(
                serde_json::to_string(&actual_view).expect("serialize"),
                recorded.view_json,
                "{} step {index} ({}): state view bytes",
                case.name,
                step.op
            );
            assert_json(
                &case.name,
                index,
                &step.op,
                "state view",
                &actual_view,
                &recorded.view,
            );
        }
    }
}

#[test]
fn constants_match_node() {
    let constants: Constants =
        serde_json::from_value(read_json(&fixtures_dir().join("constants.json")))
            .expect("constants.json");
    assert_eq!(constants.main_lane_id, MAIN_LANE_ID);
    assert_eq!(constants.default_max_repairs, DEFAULT_MAX_REPAIRS);
    let expected_tools: Vec<String> = GOVERNANCE_GATED_TOOLS
        .iter()
        .map(|tool| (*tool).to_owned())
        .collect();
    assert_eq!(constants.gated_tools, expected_tools);
}
