//! `tools::run_batch` 的批调度语义（并发 / 串行 / 中止 / panic）与
//! [`ReadOnlyRunner`] 的真读契约。
//!
//! 并发不是靠「顺序」断言的：探针记录同时在跑的条数（`max_active`）与起止事件，
//! 再用「3 条并发 < 2×单次」把「串行退化成 3×」区分开。

use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use meow_core::tools::{ReadOnlyRunner, ToolCallInput, ToolOutcome, ToolRunner, run_batch};

const PROBE_SLEEP: Duration = Duration::from_millis(10);
const ABORTED: &str = "Tool call not executed: the turn was aborted.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Start,
    End,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Event {
    name: String,
    phase: Phase,
}

/// 探针执行器：记录起止事件与峰值并发，可按工具名触发 panic / 中止。
struct Probe {
    sleep: Duration,
    abort_after: Option<&'static str>,
    panic_on: Option<&'static str>,
    events: Mutex<Vec<Event>>,
    active: AtomicUsize,
    max_active: AtomicUsize,
    aborted: AtomicBool,
}

impl Probe {
    fn new() -> Self {
        Self {
            sleep: PROBE_SLEEP,
            abort_after: None,
            panic_on: None,
            events: Mutex::new(Vec::new()),
            active: AtomicUsize::new(0),
            max_active: AtomicUsize::new(0),
            aborted: AtomicBool::new(false),
        }
    }

    fn abort_after(mut self, name: &'static str) -> Self {
        self.abort_after = Some(name);
        self
    }

    fn panic_on(mut self, name: &'static str) -> Self {
        self.panic_on = Some(name);
        self
    }

    fn push(&self, name: &str, phase: Phase) {
        self.events.lock().unwrap().push(Event {
            name: name.to_owned(),
            phase,
        });
    }

    fn events(&self) -> Vec<Event> {
        self.events.lock().unwrap().clone()
    }

    /// 实际被执行过的工具名（按开始顺序）。
    fn executed(&self) -> Vec<String> {
        self.events()
            .into_iter()
            .filter(|event| event.phase == Phase::Start)
            .map(|event| event.name)
            .collect()
    }

    fn max_active(&self) -> usize {
        self.max_active.load(Ordering::SeqCst)
    }
}

impl ToolRunner for Probe {
    fn execute(&self, call: &ToolCallInput) -> ToolOutcome {
        let running = self.active.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_active.fetch_max(running, Ordering::SeqCst);
        self.push(&call.name, Phase::Start);
        std::thread::sleep(self.sleep);
        if self.panic_on == Some(call.name.as_str()) {
            panic!("{} 炸了", call.name);
        }
        self.push(&call.name, Phase::End);
        self.active.fetch_sub(1, Ordering::SeqCst);
        if self.abort_after == Some(call.name.as_str()) {
            self.aborted.store(true, Ordering::SeqCst);
        }
        ToolOutcome::text(call.id.clone(), true)
    }

    fn should_abort(&self) -> bool {
        self.aborted.load(Ordering::SeqCst)
    }
}

fn call(id: &str, name: &str) -> ToolCallInput {
    ToolCallInput {
        id: id.to_owned(),
        name: name.to_owned(),
        arguments: "{}".to_owned(),
    }
}

fn ids(pairs: &[(ToolCallInput, ToolOutcome)]) -> Vec<String> {
    pairs.iter().map(|(call, _)| call.id.clone()).collect()
}

fn outputs(pairs: &[(ToolCallInput, ToolOutcome)]) -> Vec<String> {
    pairs
        .iter()
        .map(|(_, outcome)| outcome.output.clone())
        .collect()
}

#[test]
fn an_all_read_only_batch_runs_concurrently_and_backfills_in_call_order() {
    let single = Probe::new();
    let started = Instant::now();
    run_batch(&single, &[call("solo", "read_file")]);
    let single_elapsed = started.elapsed();

    let probe = Probe::new();
    let calls = [
        call("0", "read_file"),
        call("1", "grep"),
        call("2", "list_dir"),
    ];
    let started = Instant::now();
    let pairs = run_batch(&probe, &calls);
    let batch_elapsed = started.elapsed();

    // 并发：三条同时在跑，且总耗时远低于串行的 3×（用 2× 单次做门槛）。
    assert_eq!(probe.max_active(), 3, "三条只读调用应当同时在执行");
    assert!(
        batch_elapsed < single_elapsed * 2,
        "只读批没有并发：batch={batch_elapsed:?} single={single_elapsed:?}"
    );

    // 回填顺序 = 调用顺序，与完成顺序无关。
    assert_eq!(ids(&pairs), vec!["0", "1", "2"]);
    assert_eq!(outputs(&pairs), vec!["0", "1", "2"]);
    assert!(pairs.iter().all(|(_, outcome)| outcome.ok));
}

#[test]
fn a_mixed_batch_runs_serially_in_input_order() {
    let calls = [
        call("0", "write_file"),
        call("1", "read_file"),
        call("2", "grep"),
    ];
    let probe = Probe::new();
    let pairs = run_batch(&probe, &calls);

    let expected: Vec<Event> = [
        ("write_file", Phase::Start),
        ("write_file", Phase::End),
        ("read_file", Phase::Start),
        ("read_file", Phase::End),
        ("grep", Phase::Start),
        ("grep", Phase::End),
    ]
    .into_iter()
    .map(|(name, phase)| Event {
        name: name.to_owned(),
        phase,
    })
    .collect();
    assert_eq!(probe.events(), expected, "混合批必须严格一条结束再打下一条");
    assert_eq!(probe.max_active(), 1, "混合批里不允许出现重叠执行");
    assert_eq!(ids(&pairs), vec!["0", "1", "2"]);
    assert!(pairs.iter().all(|(_, outcome)| outcome.ok));
}

#[test]
fn an_aborted_turn_skips_the_remaining_calls() {
    let calls = [
        call("0", "read_file"),
        call("1", "write_file"),
        call("2", "grep"),
    ];
    let probe = Probe::new().abort_after("write_file");
    let pairs = run_batch(&probe, &calls);

    assert_eq!(pairs.len(), 3, "中止也要补齐每条调用的配对结果");
    assert!(pairs[0].1.ok);
    assert!(pairs[1].1.ok, "第 2 条照常执行，执行完才置 aborted");
    assert!(!pairs[2].1.ok);
    assert_eq!(pairs[2].1.output, ABORTED);
    assert_eq!(
        probe.executed(),
        vec!["read_file", "write_file"],
        "第 3 条不应被真正执行"
    );
}

#[test]
fn a_panicking_tool_does_not_take_down_the_batch() {
    let calls = [
        call("0", "read_file"),
        call("1", "grep"),
        call("2", "list_dir"),
    ];
    let probe = Probe::new().panic_on("grep");
    let pairs = run_batch(&probe, &calls);

    assert_eq!(pairs.len(), 3);
    assert!(pairs[0].1.ok);
    assert!(!pairs[1].1.ok, "panic 的那条应当是失败结果");
    assert!(pairs[1].1.output.contains("炸了"), "panic 文案要带回给模型");
    assert!(pairs[2].1.ok, "同批的其它工具不受影响");
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("meow-core-tools-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::canonicalize(&dir).unwrap()
}

#[test]
fn read_only_runner_reads_a_real_file_with_the_tool_read_contract() {
    let dir = temp_dir("read");
    std::fs::write(dir.join("hello.txt"), "hello\n").unwrap();

    let runner = ReadOnlyRunner::new(&dir);
    let outcome = runner.execute(&ToolCallInput {
        id: "0".to_owned(),
        name: "read_file".to_owned(),
        arguments: r#"{"path":"hello.txt"}"#.to_owned(),
    });
    assert!(outcome.ok, "{}", outcome.output);
    assert_eq!(outcome.output, "1: hello\n2: ");
    assert!(outcome.images.is_empty());

    // 畸形参数按空对象：list_dir 用默认 path "."。
    let listing = runner.execute(&ToolCallInput {
        id: "1".to_owned(),
        name: "list_dir".to_owned(),
        arguments: "not json".to_owned(),
    });
    assert!(listing.ok, "{}", listing.output);
    assert!(
        listing.output.contains("file hello.txt"),
        "畸形参数应当退化成空对象：{}",
        listing.output
    );

    std::fs::remove_dir_all(&dir).unwrap();
}

// ---------------------------------------------------------------------------
// 读状态表跨工具共享：`fixtures/tool-read/shared-state/`
// （`node meowcode-rs/fixtures/tool-read/shared-state/record.mjs`）
//
// 序列里既有工具调用，也有「外部改文件」：`read_file` 经 `ReadOnlyRunner` 登记，
// `edit_file` 经 `WriteRunner` 判断 stale——两条路径必须命中同一张表。
// ---------------------------------------------------------------------------

const SHARED_STATE_FIXTURES: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../fixtures/tool-read/shared-state"
);
const SHARED_ROOT_PLACEHOLDER: &str = "<root>";
const STALE_NOTE: &str = "Note: the file had changed on disk since your last read; the edit applied to the current content.";

fn shared_state_workspace(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "meow-core-shared-state-{tag}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::canonicalize(&dir).unwrap()
}

fn decode_fixture_bytes(text: &str) -> Vec<u8> {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD
        .decode(text)
        .expect("fixture 的 base64 必须合法")
}

/// 把用例的 `tree.files` 铺到盘上。
fn write_fixture_files(root: &std::path::Path, files: &serde_json::Map<String, serde_json::Value>) {
    for (relative, content) in files {
        let target = root.join(relative);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&target, decode_fixture_bytes(content.as_str().unwrap())).unwrap();
    }
}

/// 序列之后的文件树：相对路径 → 原始字节（用例不建空目录，只比文件）。
fn read_fixture_files(root: &std::path::Path) -> std::collections::BTreeMap<String, Vec<u8>> {
    fn walk(
        dir: &std::path::Path,
        prefix: &str,
        out: &mut std::collections::BTreeMap<String, Vec<u8>>,
    ) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let name = entry.file_name().to_string_lossy().into_owned();
            let relative = if prefix.is_empty() {
                name
            } else {
                format!("{prefix}/{name}")
            };
            let path = entry.path();
            if path.is_dir() {
                walk(&path, &relative, out);
            } else {
                out.insert(relative, std::fs::read(&path).unwrap());
            }
        }
    }

    let mut files = std::collections::BTreeMap::new();
    walk(root, "", &mut files);
    files
}

#[test]
fn the_read_state_table_is_shared_by_the_read_and_write_runners() {
    let table: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(format!("{SHARED_STATE_FIXTURES}/cases.json"))
            .expect("shared-state cases.json 必须存在"),
    )
    .expect("shared-state cases.json 必须是合法 JSON");
    let base = shared_state_workspace("replay");
    let mut failures: Vec<String> = Vec::new();

    for case in table["cases"].as_array().expect("cases 不是数组") {
        let name = case["name"].as_str().expect("用例缺少 name");
        let root = base.join(name);
        std::fs::create_dir_all(&root).unwrap();
        let root = std::fs::canonicalize(&root).unwrap();
        let root_text = meow_tool_write::io_error::strip_verbatim(&root.to_string_lossy());

        let recording: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(format!("{SHARED_STATE_FIXTURES}/node/{name}.json"))
                .unwrap_or_else(|error| panic!("[{name}] 读取录制失败：{error}")),
        )
        .unwrap();
        write_fixture_files(&root, case["tree"]["files"].as_object().unwrap());

        // 每条用例都从「没读过任何文件」开始：Node 录制时每条也是全新工作区。
        meow_tool_read::read_state::reset();
        let read = ReadOnlyRunner::new(&root);
        let write = meow_core::tools_write::WriteRunner::new(&root);

        let recorded_calls = recording["calls"].as_array().expect("calls 不是数组");
        let mut call_index = 0;
        for step in case["steps"].as_array().expect("steps 不是数组") {
            match step["op"].as_str().expect("步骤缺少 op") {
                // 外部改动：直接落盘，不经过任何工具（正是 stale 要识别的那一档）。
                "write" => {
                    let target = root.join(step["path"].as_str().unwrap());
                    std::fs::write(
                        &target,
                        decode_fixture_bytes(step["base64"].as_str().unwrap()),
                    )
                    .unwrap();
                }
                "call" => {
                    let tool = step["tool"].as_str().expect("调用缺少 tool");
                    let call = ToolCallInput {
                        id: format!("{name}-{call_index}"),
                        name: tool.to_owned(),
                        arguments: serde_json::to_string(&step["input"]).expect("输入必须可序列化"),
                    };
                    let outcome = if meow_core::tools::READ_ONLY_PARALLEL_TOOLS.contains(&tool) {
                        read.execute(&call)
                    } else {
                        write.execute(&call)
                    };

                    let expected = &recorded_calls[call_index];
                    let expected_output = expected["output"].as_str().unwrap();
                    let expected_ok = expected["ok"].as_bool().unwrap();
                    let actual_output = outcome.output.replace(&root_text, SHARED_ROOT_PLACEHOLDER);
                    if actual_output != expected_output || outcome.ok != expected_ok {
                        failures.push(format!(
                            "[{name}] 第 {call_index} 步（{tool}）不一致\n      Node: {expected_output:?} / ok={expected_ok}\n      Rust: {actual_output:?} / ok={}",
                            outcome.ok
                        ));
                    }
                    call_index += 1;
                }
                other => panic!("[{name}] 未知步骤：{other}"),
            }
        }

        if call_index != recorded_calls.len() {
            failures.push(format!(
                "[{name}] 调用数不一致：录制 {}，回放 {call_index}",
                recorded_calls.len()
            ));
        }

        let expected_files: std::collections::BTreeMap<String, Vec<u8>> = recording["files"]
            .as_object()
            .unwrap()
            .iter()
            .map(|(path, content)| {
                (
                    path.clone(),
                    decode_fixture_bytes(content.as_str().unwrap()),
                )
            })
            .collect();
        if read_fixture_files(&root) != expected_files {
            failures.push(format!("[{name}] 文件树不一致"));
        }

        // 钉住语义本身：录制要是录歪了（stale 提示丢了/多出来了），这里也会红。
        let last_output = recorded_calls.last().unwrap()["output"].as_str().unwrap();
        if name == "read-then-external-change-then-edit" {
            if !last_output.ends_with(STALE_NOTE) {
                failures.push(format!("[{name}] 外部改动后的编辑必须带 stale 提示"));
            }
        } else if last_output.contains(STALE_NOTE) {
            failures.push(format!("[{name}] 写工具刷新过的文件不应带 stale 提示"));
        }
    }

    let _ = std::fs::remove_dir_all(&base);
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
