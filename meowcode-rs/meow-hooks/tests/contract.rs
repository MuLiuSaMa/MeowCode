//! hook 合并语义的契约：`meowcode-rs/fixtures/hooks/` 的 92 条用例由 Node 的 `runHook`
//! 录制（`node scripts/rust-hooks-contract.mjs record`），这里逐条重放并比对四样东西：
//! 返回值、被改写后的 event、**每个 handler 被调用时的入参快照**、上报的 handler 错误。
//!
//! 入参快照是 transform 链那条规则（「后注册的 handler 看到前者改过的值」）唯一的钉子；
//! 只比最终 event 的话，中间某个 handler 拿到旧值也发现不了。

use std::cell::RefCell;
use std::path::{Path, PathBuf};

use meow_hooks::{
    HandlerOutcome, HookHandler, HookName, HookRegistration, hook_timeout_ms, run_hook,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../fixtures/hooks");

#[derive(Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
struct CaseTable {
    cases: Vec<Case>,
}

#[derive(Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
struct Case {
    name: String,
    hook: String,
    event: Value,
    #[serde(default)]
    context: Option<Value>,
    handlers: Vec<HandlerSpec>,
    #[serde(default)]
    timeout_ms: Option<f64>,
    #[serde(default)]
    env_timeout: Option<String>,
}

#[derive(Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
struct HandlerSpec {
    plugin_id: String,
    kind: String,
    #[serde(default)]
    value: Option<Value>,
    #[serde(default)]
    message: Option<String>,
}

#[derive(Deserialize, Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct Call {
    plugin_id: String,
    event: Value,
    context: Value,
}

#[derive(Deserialize, Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct RecordedError {
    plugin_id: String,
    hook: String,
    message: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Recording {
    result_text: Option<String>,
    event_text: String,
    calls: Vec<Call>,
    errors: Vec<RecordedError>,
}

fn fixtures_dir() -> PathBuf {
    Path::new(FIXTURES).to_path_buf()
}

fn text(value: &impl Serialize) -> String {
    serde_json::to_string(value).expect("契约值必须能序列化")
}

fn first_difference(left: &str, right: &str) -> String {
    let index = left
        .char_indices()
        .zip(right.chars())
        .find(|((_, a), b)| a != b)
        .map(|((index, _), _)| index)
        .unwrap_or_else(|| left.len().min(right.len()));
    let start = index.saturating_sub(60);
    let end = |text: &str| (index + 60).min(text.len());
    format!(
        "首个差异在字节 {index}\n    Node: …{}\n    Rust: …{}",
        &left[start..end(left)],
        &right[start..end(right)],
    )
}

fn run_case(case: &Case) -> Result<(), String> {
    let hook = HookName::parse(&case.hook).unwrap_or_else(|| panic!("未知 hook：{}", case.hook));
    let timeout_ms = case
        .timeout_ms
        .unwrap_or_else(|| hook_timeout_ms(case.env_timeout.as_deref()));

    let calls: RefCell<Vec<Call>> = RefCell::new(Vec::new());
    let closures: Vec<Box<dyn HookHandler>> = case
        .handlers
        .iter()
        .map(|spec| {
            let recorder = &calls;
            let spec = spec.clone();
            Box::new(move |event: &mut Value, context: Option<&Value>| {
                recorder.borrow_mut().push(Call {
                    plugin_id: spec.plugin_id.clone(),
                    event: event.clone(),
                    context: context.cloned().unwrap_or(Value::Null),
                });
                match spec.kind.as_str() {
                    "throw" => HandlerOutcome::Error(spec.message.clone().unwrap_or_default()),
                    "timeout" => HandlerOutcome::Timeout,
                    _ => HandlerOutcome::Value(spec.value.clone().unwrap_or(Value::Null)),
                }
            }) as Box<dyn HookHandler>
        })
        .collect();
    let registrations: Vec<HookRegistration<'_>> = case
        .handlers
        .iter()
        .zip(closures.iter())
        .map(|(spec, handler)| HookRegistration {
            plugin_id: &spec.plugin_id,
            handler: handler.as_ref(),
        })
        .collect();

    let mut event = case.event.clone();
    let mut errors = Vec::new();
    let result = run_hook(
        hook,
        &registrations,
        &mut event,
        case.context.as_ref(),
        timeout_ms,
        &mut errors,
    );

    let recording_path = fixtures_dir()
        .join("node")
        .join(format!("{}.json", case.name));
    let recording: Recording = serde_json::from_str(
        &std::fs::read_to_string(&recording_path).unwrap_or_else(|error| {
            panic!("{} 缺失（{error}）：先跑 record", recording_path.display())
        }),
    )
    .expect("录制必须能解析");

    let mut mismatches = Vec::new();
    let result_text = result.as_ref().map(text);
    if result_text != recording.result_text {
        mismatches.push(format!(
            "返回值\n    Node: {:?}\n    Rust: {:?}",
            recording.result_text, result_text
        ));
    }
    let event_text = text(&event);
    if event_text != recording.event_text {
        mismatches.push(format!(
            "改写后的 event {}",
            first_difference(&recording.event_text, &event_text)
        ));
    }
    let actual_calls = calls.borrow().clone();
    if text(&actual_calls) != text(&recording.calls) {
        mismatches.push(format!(
            "handler 调用快照\n    Node: {}\n    Rust: {}",
            text(&recording.calls),
            text(&actual_calls)
        ));
    }
    let actual_errors: Vec<RecordedError> = errors
        .into_iter()
        .map(|error| RecordedError {
            plugin_id: error.plugin_id,
            hook: error.hook.to_owned(),
            message: error.message,
        })
        .collect();
    if text(&actual_errors) != text(&recording.errors) {
        mismatches.push(format!(
            "上报的 handler 错误\n    Node: {}\n    Rust: {}",
            text(&recording.errors),
            text(&actual_errors)
        ));
    }

    if mismatches.is_empty() {
        Ok(())
    } else {
        Err(format!("{}\n  {}", case.name, mismatches.join("\n  ")))
    }
}

#[test]
fn hook_merging_matches_the_node_server() {
    let table: CaseTable = serde_json::from_str(
        &std::fs::read_to_string(fixtures_dir().join("cases.json"))
            .expect("fixtures/hooks/cases.json 缺失：先跑 write"),
    )
    .expect("cases.json 必须能解析");

    let failures: Vec<String> = table
        .cases
        .iter()
        .filter_map(|case| run_case(case).err())
        .collect();
    assert!(
        failures.is_empty(),
        "{} / {} 条 hook 用例与 Node 录制不一致：\n{}",
        failures.len(),
        table.cases.len(),
        failures.join("\n")
    );
}
