//! 契约：Rust 重放 `scripts/rust-loop-contract.mjs` 录下的回合循环输入矩阵。
//!
//! 每条用例的返回值（以及场景里每一步的返回值）都按 JS 的 `JSON.stringify` 序列化后，
//! 与 Node 的录制文本**逐字节**相等。比「序列化后的文本」而不是数值，是因为这些输出会
//! 原样进入模型上下文：提醒文案差一个词、`max_tokens` 差 1、判重键的键序不同，
//! 行为就变了；文本比较连 `1e+21` / `-0` / `undefined → 缺键` 的格式差异一起锁死。
//!
//! - 录制：`node scripts/rust-loop-contract.mjs record`
//! - 只比 Node：`node scripts/rust-loop-contract.mjs check`
//! - 本文件比 Rust 与录制：任何一边漂移（改口径、换键序、改舍入、改淘汰顺序）都会红。
//!
//! 场景需要真实文件（已读区间的版本校验），两边各自在临时目录里重建同一份 `files`。
//! 位置参数里的 `null` 表示 JS 的 `undefined`（JSON 没有 undefined），调用前统一折成 `None`。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use meow_context::js;
use meow_loop::loop_guard::{
    CoverageEntry, LOOP_REMIND_AT, LOOP_STRONG_REMIND_AT, LOOP_WARN_AT, LoopGuard,
    MAX_COVERAGE_FILES, MAX_READ_RANGES_PER_FILE, MIN_PARTIAL_COVERAGE, RESULT_DEDUPE_TURNS,
    RangeArg, loop_block_message,
};
use meow_loop::stable::utf16_cmp;
use meow_loop::thinking_budget::{
    MAX_THINKING_BUDGET, MIN_THINKING_BUDGET, THINKING_BUDGET_BY_EFFORT, ThinkingComplexity,
    boost_effort, complexity_boost_steps, floor_effort, resolve_thinking_budget,
    resolve_thinking_policy,
};
use meow_loop::turn_budget::{
    ALTERNATING_REPEAT_REMIND, ALTERNATING_WINDOW, CACHE_READ_WEIGHT, TURN_TOKEN_LIMIT_NOTE,
    TurnBudget, alternating_reminder, call_signature,
};
use serde_json::Value;

const CASES_JSON: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../fixtures/loop/cases.json"
));
const EXPECTED_JSON: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../fixtures/loop/expected.json"
));

/// 录制脚本要求的最小覆盖量：矩阵缩水说明有人删了用例。
const MIN_CASES: usize = 240;

fn parse(text: &str, what: &str) -> Value {
    serde_json::from_str(text).unwrap_or_else(|error| panic!("{what} 不是合法 JSON：{error}"))
}

fn text_at<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or("")
}

/// 位置参数里的 `null` 等于 JS 的 `undefined`。
fn optional_text(value: Option<&Value>) -> Option<&str> {
    match value {
        None | Some(Value::Null) => None,
        Some(value) => value.as_str(),
    }
}

/// 调用结果信封：`{ value }`；`undefined` 是 `{}`。与录制脚本的 `encode` 一一对应。
fn encode(value: Option<Value>) -> Value {
    match value {
        None => js::object(Vec::new()),
        Some(value) => js::object(vec![("value", value)]),
    }
}

/// `string | null` 的返回值：`null` 也是值，不能折成 `undefined`（信封里是 `{"value":null}`）。
fn nullable(value: Option<String>) -> Value {
    match value {
        Some(text) => encode(Some(Value::String(text))),
        None => encode(Some(Value::Null)),
    }
}

// ---------------------------------------------------------------------------
// 常量与纯函数
// ---------------------------------------------------------------------------

fn constants(module: &str) -> Value {
    let mut entries: Vec<(&str, Value)> = Vec::new();
    match module {
        "loop-guard" => {
            entries.push(("LOOP_REMIND_AT", js::number_value(LOOP_REMIND_AT as f64)));
            entries.push((
                "LOOP_STRONG_REMIND_AT",
                js::number_value(LOOP_STRONG_REMIND_AT as f64),
            ));
            entries.push(("LOOP_WARN_AT", js::number_value(LOOP_WARN_AT as f64)));
            entries.push((
                "MAX_COVERAGE_FILES",
                js::number_value(MAX_COVERAGE_FILES as f64),
            ));
            entries.push((
                "MAX_READ_RANGES_PER_FILE",
                js::number_value(MAX_READ_RANGES_PER_FILE as f64),
            ));
            entries.push((
                "MIN_PARTIAL_COVERAGE",
                js::number_value(MIN_PARTIAL_COVERAGE),
            ));
            entries.push((
                "RESULT_DEDUPE_TURNS",
                js::number_value(RESULT_DEDUPE_TURNS as f64),
            ));
        }
        "thinking-budget" => {
            entries.push(("MAX_THINKING_BUDGET", js::number_value(MAX_THINKING_BUDGET)));
            entries.push(("MIN_THINKING_BUDGET", js::number_value(MIN_THINKING_BUDGET)));
            // 档位表的键序也是录制文本的一部分：Node 的字面量顺序，不能排序。
            let mut table: Vec<(&str, Value)> = Vec::new();
            for (name, budget) in THINKING_BUDGET_BY_EFFORT {
                table.push((*name, js::number_value(*budget)));
            }
            entries.push(("THINKING_BUDGET_BY_EFFORT", js::object(table)));
        }
        "turn-budget" => {
            entries.push((
                "ALTERNATING_REPEAT_REMIND",
                js::number_value(ALTERNATING_REPEAT_REMIND as f64),
            ));
            entries.push((
                "ALTERNATING_WINDOW",
                js::number_value(ALTERNATING_WINDOW as f64),
            ));
            entries.push(("CACHE_READ_WEIGHT", js::number_value(CACHE_READ_WEIGHT)));
            entries.push((
                "TURN_TOKEN_LIMIT_NOTE",
                Value::String(TURN_TOKEN_LIMIT_NOTE.to_owned()),
            ));
        }
        "output-budget" => {
            entries.push((
                "CONTEXT_SAFETY_TOKENS",
                js::number_value(meow_loop::output_budget::CONTEXT_SAFETY_TOKENS),
            ));
            entries.push((
                "DEFAULT_MAX_OUTPUT_TOKENS",
                js::number_value(meow_loop::output_budget::DEFAULT_MAX_OUTPUT_TOKENS),
            ));
            entries.push((
                "MIN_OUTPUT_TOKENS",
                js::number_value(meow_loop::output_budget::MIN_OUTPUT_TOKENS),
            ));
        }
        other => panic!("未知模块：{other}"),
    }
    // 模块命名空间导出的顺序是字典序（JS 规范），Node 侧也按这个顺序录。
    entries.sort_by(|(left, _), (right, _)| utf16_cmp(left, right));
    js::object(entries)
}

fn levels_arg(value: Option<&Value>) -> Option<Vec<String>> {
    value.and_then(Value::as_array).map(|items| {
        items
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect()
    })
}

/// `{configuredMaxTokens, contextWindow, inputTokens, measuredInputTokens}` 的 JS 取数口径。
fn output_budget_input(input: &Value) -> (Option<f64>, Option<f64>, f64, Option<f64>) {
    let nullish = |key: &str| match input.get(key) {
        None | Some(Value::Null) => None,
        Some(value) => Some(js::to_number(value)),
    };
    let configured = nullish("configuredMaxTokens");
    let window = nullish("contextWindow");
    let input_tokens = match input.get("inputTokens") {
        None => 0.0,
        Some(value) => js::to_number(value),
    };
    // `typeof measuredInputTokens === "number"`：字符串不参与锚点。
    let measured = match input.get("measuredInputTokens") {
        Some(Value::Number(number)) => Some(number.as_f64().unwrap_or(f64::NAN)),
        _ => None,
    };
    (configured, window, input_tokens, measured)
}

fn call_fn(module: &str, name: &str, args: &[Value]) -> Option<Value> {
    let arg = |index: usize| args.get(index);
    match (module, name) {
        ("loop-guard", "loopBlockMessage") => Some(Value::String(loop_block_message(
            optional_text(arg(0)).unwrap_or(""),
        ))),
        ("thinking-budget", "resolveThinkingBudget") => {
            let input = arg(0).cloned().unwrap_or_else(|| js::object(Vec::new()));
            resolve_thinking_budget(&input).map(js::number_value)
        }
        ("thinking-budget", "boostEffort") => {
            let levels = levels_arg(arg(1));
            let steps = arg(2).map(js::to_number).unwrap_or(1.0);
            boost_effort(optional_text(arg(0)), levels.as_deref(), steps).map(Value::String)
        }
        ("thinking-budget", "floorEffort") => {
            let levels = levels_arg(arg(1));
            floor_effort(
                optional_text(arg(0)),
                levels.as_deref(),
                optional_text(arg(2)),
            )
            .map(Value::String)
        }
        ("thinking-budget", "complexityBoostSteps") => {
            let complexity = arg(0)
                .filter(|value| value.is_object())
                .map(ThinkingComplexity::from_value);
            Some(js::number_value(complexity_boost_steps(
                complexity.as_ref(),
            )))
        }
        ("thinking-budget", "resolveThinkingPolicy") => {
            let input = arg(0).cloned().unwrap_or_else(|| js::object(Vec::new()));
            Some(resolve_thinking_policy(&input))
        }
        ("turn-budget", "callSignature") => Some(Value::String(call_signature(
            optional_text(arg(0)).unwrap_or(""),
            optional_text(arg(1)).unwrap_or(""),
        ))),
        ("turn-budget", "alternatingReminder") => Some(Value::String(alternating_reminder(
            optional_text(arg(0)).unwrap_or(""),
            arg(1).map(js::to_number).unwrap_or(f64::NAN),
        ))),
        ("output-budget", "resolveOutputBudget") => {
            let input = arg(0).cloned().unwrap_or_else(|| js::object(Vec::new()));
            let (configured, window, input_tokens, measured) = output_budget_input(&input);
            Some(
                meow_loop::output_budget::resolve_output_budget(
                    configured,
                    window,
                    input_tokens,
                    measured,
                )
                .to_value(),
            )
        }
        (module, name) => panic!("未覆盖的导出：{module}.{name}"),
    }
}

// ---------------------------------------------------------------------------
// 场景：LoopGuard（真实临时工作区）
// ---------------------------------------------------------------------------

static SCENE_SEQ: AtomicUsize = AtomicUsize::new(0);

struct GuardRunner {
    dir: PathBuf,
    guards: HashMap<String, LoopGuard>,
    messages: HashMap<String, Vec<Value>>,
}

impl GuardRunner {
    fn new(files: Option<&Value>) -> Self {
        let seq = SCENE_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("meow-loop-contract-{}-{seq}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("临时工作区可创建");
        if let Some(object) = files.and_then(Value::as_object) {
            for (name, content) in object {
                let target = dir.join(name);
                if let Some(parent) = target.parent() {
                    std::fs::create_dir_all(parent).expect("子目录可创建");
                }
                std::fs::write(&target, content.as_str().unwrap_or("")).expect("fixture 文件可写");
            }
        }
        GuardRunner {
            dir,
            guards: HashMap::new(),
            messages: HashMap::new(),
        }
    }

    fn guard(&mut self, id: &str) -> &mut LoopGuard {
        self.guards.entry(id.to_owned()).or_default()
    }

    fn messages(&mut self, id: &str) -> &mut Vec<Value> {
        self.messages.entry(id.to_owned()).or_default()
    }

    fn message_snapshot(&mut self, id: &str) -> Vec<Value> {
        self.messages(id).clone()
    }

    fn cwd(&self) -> String {
        self.dir.to_string_lossy().into_owned()
    }

    fn write(&self, name: &str, content: &str) {
        let target = self.dir.join(name);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).expect("子目录可创建");
        }
        std::fs::write(target, content).expect("场景文件可写");
    }
}

impl Drop for GuardRunner {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn guard_step(runner: &mut GuardRunner, step: &Value) -> Value {
    let id = step.get("guard").and_then(Value::as_str).unwrap_or("main");
    let allow = step.get("allowOutside").is_some_and(js::truthy);
    let cwd = runner.cwd();
    let input = step.get("input").cloned().unwrap_or(Value::Null);
    match text_at(step, "op") {
        "note" => encode(Some(Value::String(runner.guard(id).note_result(
            text_at(step, "session"),
            text_at(step, "tool"),
            &input,
            text_at(step, "output"),
        )))),
        "block" => nullable(runner.guard(id).block_notice(
            text_at(step, "session"),
            text_at(step, "tool"),
            &input,
        )),
        "reset" => {
            runner.guard(id).reset(text_at(step, "session"));
            encode(None)
        }
        "dedupe" => {
            let messages = runner.message_snapshot(id);
            nullable(runner.guard(id).dedupe_repeated_result(
                text_at(step, "tool"),
                &input,
                text_at(step, "output"),
                text_at(step, "callId"),
                &messages,
            ))
        }
        "message" => {
            runner.messages(id).push(js::object(vec![
                ("role", Value::String("tool".to_owned())),
                (
                    "content",
                    Value::String(text_at(step, "content").to_owned()),
                ),
                (
                    "tool_call_id",
                    Value::String(text_at(step, "callId").to_owned()),
                ),
                (
                    "name",
                    Value::String(
                        step.get("name")
                            .and_then(Value::as_str)
                            .unwrap_or("read_file")
                            .to_owned(),
                    ),
                ),
            ]));
            encode(None)
        }
        "say" => {
            runner.messages(id).push(js::object(vec![
                ("role", Value::String("user".to_owned())),
                (
                    "content",
                    Value::String(text_at(step, "content").to_owned()),
                ),
            ]));
            encode(None)
        }
        "remember" => {
            let range = step.get("range").and_then(RangeArg::from_value);
            runner.guard(id).remember_read_range(
                &cwd,
                text_at(step, "callId"),
                &input,
                range,
                allow,
            );
            encode(None)
        }
        "rememberAt" => {
            let range = step.get("range").and_then(RangeArg::from_value);
            runner.guard(id).remember_read_range_at(
                &cwd,
                text_at(step, "callId"),
                text_at(step, "target"),
                range,
                allow,
            );
            encode(None)
        }
        "stub" => {
            let call = js::object(vec![
                ("id", Value::String(text_at(step, "callId").to_owned())),
                ("type", Value::String("function".to_owned())),
                (
                    "function",
                    js::object(vec![
                        (
                            "name",
                            Value::String(
                                step.get("callName")
                                    .and_then(Value::as_str)
                                    .unwrap_or("read_file")
                                    .to_owned(),
                            ),
                        ),
                        ("arguments", Value::String("{}".to_owned())),
                    ]),
                ),
            ]);
            let messages = runner.message_snapshot(id);
            nullable(
                runner
                    .guard(id)
                    .repeated_read_stub(&cwd, &messages, &call, &input, allow),
            )
        }
        "trim" => {
            let messages = runner.message_snapshot(id);
            nullable(runner.guard(id).trim_covered_read_prefix(
                &cwd,
                &messages,
                &input,
                text_at(step, "output"),
                allow,
            ))
        }
        "fully" => {
            let messages = runner.message_snapshot(id);
            encode(Some(Value::Bool(runner.guard(id).fully_covered(
                &cwd,
                &messages,
                text_at(step, "target"),
                allow,
            ))))
        }
        "write" => {
            runner.write(text_at(step, "path"), text_at(step, "content"));
            encode(None)
        }
        "export" => {
            let entries: Vec<Value> = runner
                .guard(id)
                .export_coverage()
                .into_iter()
                .map(|entry| {
                    let file = Path::new(&entry.file)
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    let ranges: Vec<Value> = entry
                        .ranges
                        .iter()
                        .map(|range| {
                            js::object(vec![
                                ("start", js::number_value(range.start)),
                                ("end", js::number_value(range.end)),
                            ])
                        })
                        .collect();
                    js::object(vec![
                        ("file", Value::String(file)),
                        ("total", js::number_value(entry.total)),
                        ("ranges", Value::Array(ranges)),
                    ])
                })
                .collect();
            encode(Some(Value::Array(entries)))
        }
        "restoreExported" => {
            let from = step.get("from").and_then(Value::as_str).unwrap_or("main");
            let target = step.get("guard").and_then(Value::as_str).unwrap_or("other");
            let snapshot = runner.guard(from).export_coverage();
            runner.guard(target).restore_coverage(&snapshot);
            encode(None)
        }
        "restore" => {
            let entries: Vec<CoverageEntry> = step
                .get("snapshot")
                .and_then(Value::as_array)
                .map(|items| items.iter().map(CoverageEntry::from_value).collect())
                .unwrap_or_default();
            runner.guard(id).restore_coverage(&entries);
            encode(None)
        }
        "clearReadVersions" => {
            runner.guard(id).clear_read_versions();
            encode(None)
        }
        "coverageCount" => encode(Some(js::number_value(
            runner.guard(id).export_coverage().len() as f64,
        ))),
        other => panic!("未覆盖的 guard op：{other}"),
    }
}

fn run_guard_scene(state: &Value) -> Vec<Value> {
    let mut runner = GuardRunner::new(state.get("files"));
    let steps = state
        .get("steps")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    steps
        .iter()
        .map(|step| guard_step(&mut runner, step))
        .collect()
}

// ---------------------------------------------------------------------------
// 场景：TurnBudget（纯计数器）
// ---------------------------------------------------------------------------

/// `{ reminder? }`：`CallVerdict` 在 JS 里是空对象而不是 null。
fn reminder_verdict(reminder: Option<String>) -> Value {
    match reminder {
        Some(text) => js::object(vec![("reminder", Value::String(text))]),
        None => js::object(Vec::new()),
    }
}

fn run_budget_scene(state: &Value) -> Vec<Value> {
    let max_tokens = match state
        .get("config")
        .and_then(|config| config.get("maxTokens"))
    {
        Some(Value::Number(number)) => Some(number.as_f64().unwrap_or(f64::NAN)),
        _ => None,
    };
    let mut budget = TurnBudget::new(max_tokens);
    let steps = state
        .get("steps")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut out = Vec::new();
    for step in &steps {
        let value = match text_at(step, "op") {
            // `beginRound()` 永远返回对象：`{}` 或 `{ stop }`，不是 null。
            "beginRound" => encode(Some(match budget.begin_round() {
                Some(note) => js::object(vec![("stop", Value::String(note.to_owned()))]),
                None => js::object(Vec::new()),
            })),
            "recordUsage" => {
                budget.record_usage(step.get("usage"));
                encode(None)
            }
            "used" => encode(Some(js::number_value(budget.used_tokens()))),
            "rebase" => {
                let used = step
                    .get("usedTokens")
                    .map(js::to_number)
                    .unwrap_or(f64::NAN);
                budget.rebase(used);
                encode(None)
            }
            // `observeCall()` 同样永远返回对象：`{}` 或 `{ reminder }`。
            "observe" => encode(Some(reminder_verdict(budget.observe_call(
                text_at(step, "signature"),
                step.get("mutating").is_some_and(js::truthy),
            )))),
            "observeRaw" => encode(Some(reminder_verdict(budget.observe_call(
                &call_signature(text_at(step, "tool"), text_at(step, "raw")),
                step.get("mutating").is_some_and(js::truthy),
            )))),
            other => panic!("未覆盖的 budget op：{other}"),
        };
        out.push(value);
    }
    out
}

// ---------------------------------------------------------------------------
// 回放
// ---------------------------------------------------------------------------

fn run_case(case: &Value) -> Value {
    let kind = text_at(case, "kind");
    let input = case.get("input").cloned().unwrap_or(Value::Null);
    match kind {
        "constants" => encode(Some(constants(text_at(&input, "module")))),
        "fn" => {
            let args: Vec<Value> = input
                .get("args")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            encode(call_fn(
                text_at(&input, "module"),
                text_at(&input, "fn"),
                &args,
            ))
        }
        "guardScene" => Value::Array(run_guard_scene(&input)),
        "budgetScene" => Value::Array(run_budget_scene(&input)),
        other => panic!("未知用例类型：{other}"),
    }
}

#[test]
fn rust_replays_every_recorded_case() {
    let cases = parse(CASES_JSON, "cases.json");
    let expected = parse(EXPECTED_JSON, "expected.json");
    let list = cases
        .get("cases")
        .and_then(Value::as_array)
        .expect("cases.json 必须带 cases 数组");
    assert!(
        list.len() >= MIN_CASES,
        "用例矩阵缩水：{} < {MIN_CASES}",
        list.len()
    );

    let recorded: HashMap<&str, &str> = expected
        .get("results")
        .and_then(Value::as_array)
        .expect("expected.json 必须带 results 数组")
        .iter()
        .map(|entry| (text_at(entry, "name"), text_at(entry, "json")))
        .collect();
    assert_eq!(
        recorded.len(),
        list.len(),
        "cases.json 与 expected.json 的用例数不一致：先重跑 record"
    );

    let mut failures: Vec<String> = Vec::new();
    for case in list {
        let name = text_at(case, "name");
        let Some(want) = recorded.get(name) else {
            failures.push(format!("{name}: 没有录制值"));
            continue;
        };
        let actual = js::stringify(&run_case(case));
        if actual != *want {
            failures.push(format!("{name}:\n  录制 {want}\n  Rust {actual}"));
        }
    }

    assert!(
        failures.is_empty(),
        "Rust 与 Node 录制漂移（{} 条）：\n{}",
        failures.len(),
        failures.join("\n")
    );
}

#[test]
fn every_recorded_case_has_a_rust_case() {
    let cases = parse(CASES_JSON, "cases.json");
    let expected = parse(EXPECTED_JSON, "expected.json");
    let names: Vec<&str> = cases
        .get("cases")
        .and_then(Value::as_array)
        .expect("cases 数组")
        .iter()
        .map(|case| text_at(case, "name"))
        .collect();
    for entry in expected
        .get("results")
        .and_then(Value::as_array)
        .expect("results 数组")
    {
        let name = text_at(entry, "name");
        assert!(
            names.contains(&name),
            "录制里有 {name}，cases.json 里却没有：两侧不同步"
        );
    }
}
