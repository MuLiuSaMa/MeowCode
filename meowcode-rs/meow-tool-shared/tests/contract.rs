//! 工具层共享件与动态工具注册表的契约：`meowcode-rs/fixtures/tool-shared/expected.json`
//! （`node scripts/rust-tool-shared-contract.mjs record`）。
//!
//! 全部按 `JSON.stringify` 的原文逐字节比：键序、可选字段缺省、数字格式都是契约。
//! 失败时报**首个差异位置与上下文**，方便定位到是实现错还是 fixture 假象。
//!
//! 模块私有的函数（`toolResult` / `searchDynamicTools` / `parseMemoryScope` /
//! `isInsideToolOutput` / `textFileProblem` / `clipDescription` / `fitDynamicDefinition` /
//! `executeDynamicTool`）只能通过导出的 `executeTool` / `registerDynamicTool` /
//! `listDynamicToolDefinitions` 观察，所以 flow 段是一条**单进程时间线**：
//! Node 侧是模块级单例，Rust 侧用同一个 [`DynamicToolRegistry`] 逐条重放。

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use meow_patch::TextFailure;
use meow_tool_shared::exec::{
    AbortSignal, BuiltinFuture, BuiltinTools, Thrown, ToolRunOptions, execute_tool,
};
use meow_tool_shared::jsutil::js_string_of;
use meow_tool_shared::registry::{
    ADMIT_TOOL_NAME, BUILTIN_TOOL_NAMES, DynamicContract, DynamicExecutor, DynamicFuture,
    DynamicTool, DynamicToolRegistry,
};
use meow_tool_shared::shape::{
    degrade_structured_output, truncate_middle, truncate_output, truncate_with_spill,
};
use meow_tool_shared::text_file::{is_inside_tool_output, parse_memory_scope, text_file_problem};
use meow_tool_shared::tool_result::ToolResult;
use serde_json::{Map, Value};

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../fixtures/tool-shared");

fn fixture() -> Value {
    let text = std::fs::read_to_string(Path::new(FIXTURES).join("expected.json"))
        .expect("fixtures/tool-shared/expected.json 缺失：先跑 node scripts/rust-tool-shared-contract.mjs record");
    serde_json::from_str(&text).expect("expected.json 必须能解析")
}

// ---------------------------------------------------------------------------
// 逐字节比对：报首个差异位置 + 上下文
// ---------------------------------------------------------------------------

/// 断言两段文本逐字节相同；不同时报出首个差异的字节偏移与两侧上下文。
#[track_caller]
fn assert_bytes_eq(label: &str, actual: &str, expected: &str) {
    if actual == expected {
        return;
    }
    let actual_bytes = actual.as_bytes();
    let expected_bytes = expected.as_bytes();
    let offset = actual_bytes
        .iter()
        .zip(expected_bytes.iter())
        .position(|(left, right)| left != right)
        .unwrap_or_else(|| actual_bytes.len().min(expected_bytes.len()));
    let window = |text: &str| {
        let bytes = text.as_bytes();
        let start = offset.saturating_sub(48);
        let end = (offset + 48).min(bytes.len());
        let slice = String::from_utf8_lossy(&bytes[start..end]).replace('\n', "\\n");
        format!("[{start}..{end}] {slice:?}")
    };
    panic!(
        "{label}: 第 {offset} 字节起不同\n  actual   (len={}) {}\n  expected (len={}) {}",
        actual.len(),
        window(actual),
        expected.len(),
        window(expected)
    );
}

fn json_text(value: &Value) -> String {
    meow_context::js::stringify(value)
}

/// fixture 里的可空字符串：`null` 渲染成字面量 `"null"`，字符串原样（不做 JSON 引号）。
fn optional_text(value: &Value) -> &str {
    value.as_str().unwrap_or("null")
}

fn temp_workspace(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "meow-tool-shared-contract-{name}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::canonicalize(&dir).unwrap_or(dir)
}

// ---------------------------------------------------------------------------
// 纯函数矩阵
// ---------------------------------------------------------------------------

#[test]
fn constants_match_node() {
    let expected = fixture();
    let constants = &expected["constants"];
    assert_bytes_eq(
        "TOOL_OUTPUT_DIR",
        meow_tool_core::TOOL_OUTPUT_DIR,
        constants["toolOutputDir"].as_str().unwrap(),
    );
    let recorded: Vec<&str> = constants["builtinToolNames"]
        .as_array()
        .unwrap()
        .iter()
        .map(|value| value.as_str().unwrap())
        .collect();
    assert_eq!(
        BUILTIN_TOOL_NAMES.to_vec(),
        recorded,
        "保留名表必须与 Node 的 toolDefinitions 逐项一致"
    );
    assert_eq!(ADMIT_TOOL_NAME, constants["admitName"].as_str().unwrap());
}

#[test]
fn truncate_output_matrix_matches_node() {
    let expected = fixture();
    let texts = expected["texts"].as_array().unwrap();
    let mut checked = 0usize;
    for case in expected["truncateOutput"].as_array().unwrap() {
        let text = texts[case["textIndex"].as_u64().unwrap() as usize]
            .as_str()
            .unwrap();
        let max_tokens = case["maxTokens"].as_f64();
        let actual = truncate_output(text, max_tokens);
        let label = format!(
            "truncateOutput[{}] maxTokens={max_tokens:?}",
            case["textIndex"]
        );
        assert_bytes_eq(
            &format!("{label}.output"),
            &actual.output,
            case["output"].as_str().unwrap(),
        );
        assert_eq!(
            actual.truncated,
            case["truncated"].as_bool().unwrap(),
            "{label}"
        );
        checked += 1;
    }
    assert!(checked > 0);
}

#[test]
fn truncate_middle_matrix_matches_node() {
    let expected = fixture();
    let texts = expected["texts"].as_array().unwrap();
    for case in expected["truncateMiddle"].as_array().unwrap() {
        let text = texts[case["textIndex"].as_u64().unwrap() as usize]
            .as_str()
            .unwrap();
        let max_tokens = case["maxTokens"].as_f64();
        let actual = truncate_middle(text, max_tokens);
        let label = format!(
            "truncateMiddle[{}] maxTokens={max_tokens:?}",
            case["textIndex"]
        );
        assert_bytes_eq(
            &format!("{label}.output"),
            &actual.output,
            case["output"].as_str().unwrap(),
        );
        assert_eq!(
            actual.truncated,
            case["truncated"].as_bool().unwrap(),
            "{label}"
        );
        assert_bytes_eq(
            &format!("{label}.omitted"),
            &meow_context::js::number_to_string(actual.omitted),
            &json_text(&case["omitted"]),
        );
        assert_eq!(
            actual.lines as u64,
            case["lines"].as_u64().unwrap(),
            "{label}.lines"
        );
    }
}

// ---------------------------------------------------------------------------
// 落盘（临时工作区）
// ---------------------------------------------------------------------------

/// 落盘文件名里的时间戳与随机后缀换成占位符，与录制脚本的归一化一致。
fn normalize(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let bytes: Vec<char> = text.chars().collect();
    let mut index = 0;
    while index < bytes.len() {
        if let Some(stamp_len) = match_stamp(&bytes, index) {
            out.push_str("<stamp>");
            index += stamp_len;
            continue;
        }
        if let Some(id_len) = match_log_suffix(&bytes, index) {
            out.push_str("-<id>.log");
            index += id_len;
            continue;
        }
        out.push(bytes[index]);
        index += 1;
    }
    out
}

/// `\d{4}-\d{2}-\d{2}T[\d-]+Z`
fn match_stamp(chars: &[char], start: usize) -> Option<usize> {
    let digits = |offset: usize, count: usize| -> bool {
        (0..count).all(|i| {
            chars
                .get(start + offset + i)
                .is_some_and(char::is_ascii_digit)
        })
    };
    if !digits(0, 4) || chars.get(start + 4) != Some(&'-') {
        return None;
    }
    if !digits(5, 2) || chars.get(start + 7) != Some(&'-') {
        return None;
    }
    if !digits(8, 2) || chars.get(start + 10) != Some(&'T') {
        return None;
    }
    let mut index = start + 11;
    while chars
        .get(index)
        .is_some_and(|c| c.is_ascii_digit() || *c == '-')
    {
        index += 1;
    }
    if index == start + 11 || chars.get(index) != Some(&'Z') {
        return None;
    }
    Some(index + 1 - start)
}

/// `-[0-9a-f]{8}\.log`
fn match_log_suffix(chars: &[char], start: usize) -> Option<usize> {
    if chars.get(start) != Some(&'-') {
        return None;
    }
    for offset in 1..=8 {
        if !chars
            .get(start + offset)
            .is_some_and(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        {
            return None;
        }
    }
    let tail: String = chars[start + 9..start + 13].iter().collect();
    if tail == ".log" { Some(13) } else { None }
}

fn read_spilled(workspace: &Path, spilled: Option<&str>) -> Option<String> {
    let spilled = spilled?;
    let file = workspace.join(spilled.replace('/', std::path::MAIN_SEPARATOR_STR));
    std::fs::read_to_string(file).ok()
}

#[test]
fn truncate_with_spill_matches_node() {
    let expected = fixture();
    for case in expected["truncateWithSpill"].as_array().unwrap() {
        let name = if case["breakPersist"].as_bool().unwrap_or(false) {
            "spill-broken"
        } else {
            "spill"
        };
        let workspace = temp_workspace(name);
        if case["breakPersist"].as_bool().unwrap_or(false) {
            // `.meowcode` 换成一个普通文件：mkdir(recursive) 必然失败，走「没有落盘路径」的提示。
            std::fs::write(workspace.join(".meowcode"), "not a directory").unwrap();
        }
        let actual = truncate_with_spill(
            &workspace,
            case["tool"].as_str().unwrap(),
            case["text"].as_str().unwrap(),
            case["maxTokens"].as_f64(),
        );
        let label = format!(
            "truncateWithSpill tool={} maxTokens={:?}",
            case["tool"], case["maxTokens"]
        );
        assert_bytes_eq(
            &format!("{label}.output"),
            &normalize(&actual.output),
            case["output"].as_str().unwrap(),
        );
        assert_eq!(
            actual.truncated,
            case["truncated"].as_bool().unwrap(),
            "{label}"
        );
        assert_bytes_eq(
            &format!("{label}.spilled"),
            &normalize(actual.spilled.as_deref().unwrap_or("null")),
            optional_text(&case["spilled"]),
        );
        let content = read_spilled(&workspace, actual.spilled.as_deref());
        assert_bytes_eq(
            &format!("{label}.spilledContent"),
            content.as_deref().unwrap_or("null"),
            optional_text(&case["spilledContent"]),
        );
        let _ = std::fs::remove_dir_all(&workspace);
    }
}

#[test]
fn degrade_structured_output_matches_node() {
    let expected = fixture();
    for case in expected["degradeStructuredOutput"].as_array().unwrap() {
        let broken = case["breakPersist"].as_bool().unwrap_or(false);
        let workspace = temp_workspace(if broken { "degrade-broken" } else { "degrade" });
        if broken {
            std::fs::write(workspace.join(".meowcode"), "not a directory").unwrap();
        }
        let actual = degrade_structured_output(
            &workspace,
            case["tool"].as_str().unwrap(),
            case["output"].as_str().unwrap(),
            case["spillText"].as_str(),
        );
        let label = format!(
            "degradeStructuredOutput tool={} alreadyCapped={}",
            case["tool"],
            case["spillText"].is_string()
        );
        let recorded = &case["result"];
        assert_bytes_eq(
            &format!("{label}.output"),
            &normalize(&actual.output),
            recorded["output"].as_str().unwrap(),
        );
        assert_eq!(
            actual.truncated,
            recorded["truncated"].as_bool().unwrap(),
            "{label}"
        );
        assert_bytes_eq(
            &format!("{label}.spilled"),
            &normalize(actual.spilled.as_deref().unwrap_or("null")),
            optional_text(&recorded["spilled"]),
        );
        let content = read_spilled(&workspace, actual.spilled.as_deref());
        assert_bytes_eq(
            &format!("{label}.spilledContent"),
            content.as_deref().unwrap_or("null"),
            optional_text(&case["spilledContent"]),
        );
        let _ = std::fs::remove_dir_all(&workspace);
    }
}

// ---------------------------------------------------------------------------
// textFileProblem / parseMemoryScope / isInsideToolOutput
// ---------------------------------------------------------------------------

#[test]
fn text_file_problem_copy_matches_node() {
    let expected = fixture();
    for case in expected["textFileProblem"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let reason = match case["reason"].as_str().unwrap() {
            "directory" => TextFailure::Directory,
            "binary" => TextFailure::Binary,
            "not-utf8" => TextFailure::NotUtf8,
            "too-large" => TextFailure::TooLarge,
            "missing" => TextFailure::Missing,
            // 成功读取的两个用例不是 textFileProblem 的输出，跳过（它们只用来确认
            // 「成功路径不会误报」）。
            _ => continue,
        };
        let actual = text_file_problem(name, reason, case["size"].as_u64().unwrap());
        assert_bytes_eq(
            &format!("textFileProblem[{name}]"),
            actual.output(),
            case["output"].as_str().unwrap(),
        );
        assert!(!actual.ok(), "{name} 必须是失败结果");
        assert!(!case["ok"].as_bool().unwrap(), "fixture 侧也应是失败结果");
    }
}

#[test]
fn memory_scope_matches_node() {
    let expected = fixture();
    for case in expected["memoryScope"].as_array().unwrap() {
        let scope = &case["scope"];
        let rejected = parse_memory_scope(Some(scope)).is_none();
        assert_eq!(
            rejected,
            case["rejected"].as_bool().unwrap(),
            "parseMemoryScope({}) ",
            json_text(scope)
        );
    }
}

#[test]
fn is_inside_tool_output_matches_node() {
    let expected = fixture();
    let workspace = temp_workspace("inside");
    let big = (0..600)
        .map(|index| format!("row {index} {}", "z".repeat(40)))
        .collect::<Vec<_>>()
        .join("\n");
    let outside = temp_workspace("inside-outside");
    for case in expected["insideToolOutput"].as_array().unwrap() {
        let recorded_path = case["path"].as_str().unwrap();
        let allow_outside = case["allowOutside"].as_bool().unwrap();
        let target = if recorded_path.starts_with("<outside>") {
            outside.join("big.txt")
        } else {
            workspace.join(recorded_path.replace('/', std::path::MAIN_SEPARATOR_STR))
        };
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&target, &big).unwrap();
        let resolved = meow_patch::paths::resolve_tool_path(
            &workspace,
            &target.to_string_lossy(),
            allow_outside,
        )
        .unwrap();
        let actual = is_inside_tool_output(&workspace, &resolved);
        assert_eq!(
            actual,
            case["inside"].as_bool().unwrap(),
            "isInsideToolOutput({recorded_path})"
        );
    }
    let _ = std::fs::remove_dir_all(&workspace);
    let _ = std::fs::remove_dir_all(&outside);
}

// ---------------------------------------------------------------------------
// 操作流：注册表 / tool_search / executeTool 分发
// ---------------------------------------------------------------------------

/// 假动态工具的执行体：按 fixture 的 `behavior` 表演，并把自己看到的入参记下来。
struct FixtureExecutor {
    behavior: Value,
    observed: Arc<Mutex<Vec<Value>>>,
}

impl FixtureExecutor {
    fn signal_snapshot(signal: Option<&AbortSignal>) -> Value {
        let Some(signal) = signal else {
            return Value::Null;
        };
        let reason = signal.reason();
        let mut map = Map::new();
        map.insert("aborted".to_owned(), Value::Bool(signal.aborted()));
        map.insert(
            "reason".to_owned(),
            match &reason {
                None => Value::Null,
                Some(reason) => Value::String(reason.to_js_string()),
            },
        );
        map.insert(
            "reasonMessage".to_owned(),
            match reason.as_ref().and_then(AbortReasonMessage::of) {
                Some(message) => Value::String(message),
                None => Value::Null,
            },
        );
        Value::Object(map)
    }
}

/// `signal.reason && typeof signal.reason.message === "string" ? ... : null`
struct AbortReasonMessage;

impl AbortReasonMessage {
    fn of(reason: &meow_tool_shared::exec::AbortReason) -> Option<String> {
        reason.message()
    }
}

impl DynamicExecutor for FixtureExecutor {
    fn execute<'a>(
        &'a self,
        input: Option<&'a Value>,
        _workspace: &'a Path,
        options: ToolRunOptions,
    ) -> DynamicFuture<'a> {
        let behavior = self.behavior.clone();
        let observed = self.observed.clone();
        Box::pin(async move {
            let mut entry = Map::new();
            entry.insert("inputIsUndefined".to_owned(), Value::Bool(input.is_none()));
            entry.insert("input".to_owned(), input.cloned().unwrap_or(Value::Null));
            entry.insert(
                "workspace".to_owned(),
                Value::String("<workspace>".to_owned()),
            );
            entry.insert(
                "optionKeys".to_owned(),
                Value::Array(
                    options
                        .option_keys()
                        .into_iter()
                        .map(|key| Value::String(key.to_owned()))
                        .collect(),
                ),
            );
            entry.insert(
                "allowOutsideWorkspace".to_owned(),
                options
                    .allow_outside_workspace
                    .map(Value::Bool)
                    .unwrap_or(Value::Null),
            );
            entry.insert(
                "extraReadRoots".to_owned(),
                options
                    .extra_read_roots
                    .as_ref()
                    .map(|roots| Value::Array(roots.iter().cloned().map(Value::String).collect()))
                    .unwrap_or(Value::Null),
            );
            entry.insert(
                "sandbox".to_owned(),
                options
                    .sandbox
                    .clone()
                    .map(Value::String)
                    .unwrap_or(Value::Null),
            );
            entry.insert(
                "signalAtEntry".to_owned(),
                Self::signal_snapshot(options.signal.as_ref()),
            );
            observed.lock().unwrap().push(Value::Object(entry.clone()));
            run_behavior(&behavior, options.signal.clone(), &observed).await
        })
    }
}

/// 行为表演器；`observed` 里最近一条记录会被补上 `signalAtAbort`（awaitAbort 用例）。
fn push_signal_at_abort(observed: &Arc<Mutex<Vec<Value>>>, snapshot: Value) {
    let mut list = observed.lock().unwrap();
    if let Some(Value::Object(entry)) = list.last_mut() {
        entry.insert("signalAtAbort".to_owned(), snapshot);
    }
}

fn run_behavior<'a>(
    behavior: &'a Value,
    signal: Option<AbortSignal>,
    observed: &'a Arc<Mutex<Vec<Value>>>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<ToolResult, Thrown>> + Send + 'a>> {
    Box::pin(async move {
        match behavior["kind"].as_str().unwrap_or("return") {
            "return" => Ok(ToolResult::from_value(&behavior["result"])),
            "throw" => Err(Thrown::from_value(&behavior["value"])),
            "sleep" => {
                let ms = behavior["ms"].as_f64().unwrap_or(0.0);
                tokio::time::sleep(std::time::Duration::from_secs_f64(ms / 1000.0)).await;
                run_behavior(&behavior["then"], signal, observed).await
            }
            "awaitAbort" => {
                let Some(signal) = signal else {
                    push_signal_at_abort(observed, Value::Null);
                    return Ok(ToolResult::new("no-signal", true));
                };
                signal.wait_aborted().await;
                push_signal_at_abort(observed, FixtureExecutor::signal_snapshot(Some(&signal)));
                run_behavior(&behavior["then"], Some(signal), observed).await
            }
            other => panic!("unknown behavior: {other}"),
        }
    })
}

/// 把 fixture 的 `optionsSpec` 还原成 [`ToolRunOptions`]，并按需起一个后台 abort。
fn build_options(spec: &Value) -> (ToolRunOptions, Option<tokio::task::JoinHandle<()>>) {
    let mut options = ToolRunOptions::default();
    if let Some(value) = spec.get("allowOutsideWorkspace") {
        options.allow_outside_workspace = value.as_bool();
    }
    if let Some(value) = spec.get("extraReadRoots") {
        options.extra_read_roots = Some(
            value
                .as_array()
                .unwrap()
                .iter()
                .map(|item| item.as_str().unwrap().to_owned())
                .collect(),
        );
    }
    if let Some(value) = spec.get("sandbox") {
        options.sandbox = value.as_str().map(str::to_owned);
    }
    if let Some(value) = spec.get("vision") {
        options.vision = value.as_bool();
    }
    let mut handle = None;
    if let Some(signal_spec) = spec.get("signal") {
        let controller = AbortSignal::new();
        let reason = signal_spec
            .get("reason")
            .map(Thrown::from_value)
            .map(meow_tool_shared::exec::AbortReason::Value);
        match signal_spec["mode"].as_str().unwrap() {
            "aborted" => controller.abort(reason),
            "abortAfterMs" => {
                let ms = signal_spec["ms"].as_f64().unwrap_or(0.0);
                let child = controller.clone();
                handle = Some(tokio::spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_secs_f64(ms / 1000.0)).await;
                    child.abort(reason);
                }));
            }
            other => panic!("unknown signal mode: {other}"),
        }
        options.signal = Some(controller);
    }
    (options, handle)
}

fn build_tool(spec: &Value, observed: Arc<Mutex<Vec<Value>>>) -> DynamicTool {
    DynamicTool {
        definition: spec.get("definition").cloned().unwrap_or(Value::Null),
        requires_approval: spec
            .get("requiresApproval")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        contract: spec
            .get("contract")
            .filter(|value| !value.is_null())
            .and_then(|value| serde_json::from_value::<DynamicContract>(value.clone()).ok()),
        executor: Arc::new(FixtureExecutor {
            behavior: spec.get("behavior").cloned().unwrap_or(Value::Null),
            observed,
        }),
    }
}

struct NoBuiltins;

impl BuiltinTools for NoBuiltins {
    fn execute<'a>(
        &'a self,
        _name: &'a str,
        _args: &'a Value,
        _workspace: &'a Path,
        _options: ToolRunOptions,
    ) -> BuiltinFuture<'a> {
        Box::pin(async { None })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn flow_matches_node() {
    let expected = fixture();
    let workspace = temp_workspace("flow");
    let mut registry = DynamicToolRegistry::new();
    let mut observations: std::collections::HashMap<String, Arc<Mutex<Vec<Value>>>> =
        std::collections::HashMap::new();

    for (index, step) in expected["flow"].as_array().unwrap().iter().enumerate() {
        let label = format!("flow[{index}] {}", step["op"]);
        let expect = &step["expect"];
        match step["op"].as_str().unwrap() {
            "version" => {
                assert_eq!(
                    registry.dynamic_tools_version(),
                    expect["version"].as_u64().unwrap(),
                    "{label}"
                );
            }
            "list" => {
                let definitions = registry
                    .list_dynamic_tool_definitions()
                    .unwrap_or_else(|error| panic!("{label}: {error}"));
                let text = meow_context::js::stringify(&Value::Array(definitions));
                assert_bytes_eq(
                    &format!("{label}.definitions"),
                    &text,
                    expect["definitions"].as_str().unwrap(),
                );
                assert_bytes_eq(
                    &format!("{label}.deferred"),
                    &json_text(&Value::Array(
                        registry
                            .deferred_dynamic_tool_names()
                            .into_iter()
                            .map(Value::String)
                            .collect(),
                    )),
                    &json_text(&expect["deferred"]),
                );
            }
            "deferred" => {
                assert_bytes_eq(
                    &format!("{label}.deferred"),
                    &json_text(&Value::Array(
                        registry
                            .deferred_dynamic_tool_names()
                            .into_iter()
                            .map(Value::String)
                            .collect(),
                    )),
                    &json_text(&expect["deferred"]),
                );
            }
            "has" => {
                let name = step["name"].as_str().unwrap();
                assert_eq!(
                    registry.has_dynamic_tool(name),
                    expect["result"].as_bool().unwrap(),
                    "{label} {name}"
                );
            }
            "requiringApproval" => {
                let name = step["name"].as_str().unwrap();
                assert_eq!(
                    registry.is_dynamic_tool_requiring_approval(name),
                    expect["result"].as_bool().unwrap(),
                    "{label} {name}"
                );
            }
            "contractOf" => {
                let name = step["name"].as_str().unwrap();
                let actual = registry
                    .tool_contract_of(name)
                    .map(|contract| serde_json::to_value(contract).unwrap())
                    .unwrap_or(Value::Null);
                assert_bytes_eq(
                    &format!("{label} {name}"),
                    &json_text(&actual),
                    &json_text(&expect["contract"]),
                );
            }
            "parallelSafe" => {
                let name = step["name"].as_str().unwrap();
                assert_eq!(
                    registry.is_tool_parallel_safe(name),
                    expect["result"].as_bool().unwrap(),
                    "{label} {name}"
                );
            }
            "promote" => {
                let name = step["name"].as_str().unwrap();
                let actual = registry.promote_dynamic_tool(name);
                assert_eq!(
                    actual,
                    expect["result"].as_bool().unwrap(),
                    "{label} {name}"
                );
                assert_eq!(
                    registry.dynamic_tools_version(),
                    expect["version"].as_u64().unwrap(),
                    "{label} version"
                );
            }
            "unregister" => {
                let name = step["name"].as_str().unwrap();
                registry.unregister_dynamic_tool(name);
                assert_eq!(
                    registry.dynamic_tools_version(),
                    expect["version"].as_u64().unwrap(),
                    "{label} version"
                );
                assert_eq!(
                    registry.has_dynamic_tool(name),
                    expect["has"].as_bool().unwrap(),
                    "{label} has"
                );
                assert_bytes_eq(
                    &format!("{label}.deferred"),
                    &json_text(&Value::Array(
                        registry
                            .deferred_dynamic_tool_names()
                            .into_iter()
                            .map(Value::String)
                            .collect(),
                    )),
                    &json_text(&expect["deferred"]),
                );
            }
            "register" => {
                let name = step["name"].as_str().unwrap();
                let observed = Arc::new(Mutex::new(Vec::new()));
                observations.insert(name.to_owned(), observed.clone());
                let tool = build_tool(&step["spec"], observed);
                let outcome = registry.register_dynamic_tool(name, tool);
                let recorded_throws = expect["throws"].as_str();
                match (outcome, recorded_throws) {
                    (Err(error), Some(expected_error)) => {
                        assert_bytes_eq(&format!("{label} {name} throws"), &error, expected_error);
                    }
                    (Ok(outcome), None) => {
                        let actual = serde_json::to_value(outcome).unwrap();
                        assert_bytes_eq(
                            &format!("{label} {name} result"),
                            &json_text(&actual),
                            &json_text(&expect["result"]),
                        );
                    }
                    (outcome, recorded) => panic!(
                        "{label} {name}: 实现与 fixture 的抛错/返回不一致（actual={outcome:?}, recorded={recorded:?}）"
                    ),
                }
                assert_eq!(
                    registry.dynamic_tools_version(),
                    expect["version"].as_u64().unwrap(),
                    "{label} version"
                );
            }
            "fit" => {
                let name = step["name"].as_str().unwrap();
                let observed = Arc::new(Mutex::new(Vec::new()));
                observations.insert(name.to_owned(), observed.clone());
                let tool = DynamicTool {
                    definition: step["definition"].clone(),
                    requires_approval: false,
                    contract: None,
                    executor: Arc::new(FixtureExecutor {
                        behavior: Value::Null,
                        observed,
                    }),
                };
                // 录制脚本把 register / promote / list 的抛错都记进同一个 `throws`，
                // 所以这里也是「先跑完三步，再统一比」。
                let mut thrown: Option<String> = None;
                let mut list_text: Option<String> = None;
                let mut result_value = Value::Null;
                match registry.register_dynamic_tool(name, tool) {
                    Err(error) => thrown = Some(error),
                    Ok(outcome) => {
                        result_value = serde_json::to_value(&outcome).unwrap();
                        if outcome.ok {
                            registry.promote_dynamic_tool(name);
                            match registry.list_dynamic_tool_definitions() {
                                Ok(definitions) => {
                                    list_text = Some(meow_context::js::stringify(&Value::Array(
                                        definitions,
                                    )));
                                }
                                Err(error) => thrown = Some(error),
                            }
                            registry.unregister_dynamic_tool(name);
                        }
                    }
                }
                assert_bytes_eq(
                    &format!("{label} {name} result"),
                    &json_text(&result_value),
                    &json_text(&expect["result"]),
                );
                assert_bytes_eq(
                    &format!("{label} {name} throws"),
                    thrown.as_deref().unwrap_or("null"),
                    optional_text(&expect["throws"]),
                );
                assert_bytes_eq(
                    &format!("{label} {name} list"),
                    list_text.as_deref().unwrap_or("null"),
                    optional_text(&expect["list"]),
                );
                assert_eq!(
                    registry.dynamic_tools_version(),
                    expect["version"].as_u64().unwrap(),
                    "{label} version"
                );
            }
            "search" => {
                let args = &step["args"];
                let result = execute_tool(
                    &mut registry,
                    &NoBuiltins,
                    "tool_search",
                    Some(args),
                    &workspace,
                    ToolRunOptions::default(),
                )
                .await;
                assert_bytes_eq(
                    &format!("{label} {} result", json_text(args)),
                    &normalize(&result.to_json_text()),
                    &json_text(&expect["result"]),
                );
            }
            "execute" => {
                let name = step["name"].as_str().unwrap();
                let observed = observations
                    .get(name)
                    .cloned()
                    .unwrap_or_else(|| Arc::new(Mutex::new(Vec::new())));
                observed.lock().unwrap().clear();
                let (options, handle) = build_options(&step["optionsSpec"]);
                let input = if step["inputIsUndefined"].as_bool().unwrap_or(false) {
                    None
                } else {
                    Some(&step["input"])
                };
                let result =
                    execute_tool(&mut registry, &NoBuiltins, name, input, &workspace, options)
                        .await;
                if let Some(handle) = handle {
                    handle.abort();
                }
                assert_bytes_eq(
                    &format!("{label} {name} result"),
                    &normalize(&result.to_json_text()),
                    &json_text(&expect["result"]),
                );
                let seen = observed.lock().unwrap().clone();
                assert_bytes_eq(
                    &format!("{label} {name} observed"),
                    &json_text(&Value::Array(seen)),
                    &json_text(&expect["observed"]),
                );
                let content = read_spilled(&workspace, result.spilled());
                assert_bytes_eq(
                    &format!("{label} {name} spilledContent"),
                    content.as_deref().unwrap_or("null"),
                    optional_text(&expect["spilledContent"]),
                );
            }
            "retiredCap" => {
                let names: Vec<&str> = step["names"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|value| value.as_str().unwrap())
                    .collect();
                for name in &names {
                    let observed = Arc::new(Mutex::new(Vec::new()));
                    let tool = DynamicTool {
                        definition: serde_json::json!({
                            "type": "function",
                            "function": {
                                "name": name,
                                "description": "cap probe",
                                "parameters": { "type": "object", "properties": {} }
                            }
                        }),
                        requires_approval: false,
                        contract: None,
                        executor: Arc::new(FixtureExecutor {
                            behavior: serde_json::json!({
                                "kind": "return",
                                "result": { "output": "x", "ok": true }
                            }),
                            observed,
                        }),
                    };
                    registry.register_dynamic_tool(name, tool).unwrap();
                }
                for name in &names {
                    registry.unregister_dynamic_tool(name);
                }
                let mut retired_count = 0usize;
                let mut evicted: Vec<Value> = Vec::new();
                for name in &names {
                    let result = execute_tool(
                        &mut registry,
                        &NoBuiltins,
                        name,
                        Some(&Value::Object(Map::new())),
                        &workspace,
                        ToolRunOptions::default(),
                    )
                    .await;
                    if result.output().contains("temporarily unavailable") {
                        retired_count += 1;
                    } else {
                        evicted.push(Value::String((*name).to_owned()));
                    }
                }
                assert_eq!(
                    retired_count as u64,
                    expect["retiredCount"].as_u64().unwrap(),
                    "{label} retiredCount"
                );
                assert_bytes_eq(
                    &format!("{label} evicted"),
                    &json_text(&Value::Array(evicted)),
                    &json_text(&expect["evicted"]),
                );
                assert_eq!(
                    registry.dynamic_tools_version(),
                    expect["version"].as_u64().unwrap(),
                    "{label} version"
                );
            }
            other => panic!("unknown flow op: {other}"),
        }
    }

    let _ = std::fs::remove_dir_all(&workspace);
}

/// `String(value)` 的独立冒烟：`executeTool` 的 catch 与 `tool_search` 的 query 归一化都靠它。
#[test]
fn js_string_of_covers_the_fixture_shapes() {
    assert_eq!(js_string_of(Some(&serde_json::json!(false))), "false");
    assert_eq!(js_string_of(Some(&serde_json::json!([1, null, 2]))), "1,,2");
    assert_eq!(
        js_string_of(Some(&serde_json::json!({ "a": 1 }))),
        "[object Object]"
    );
}
