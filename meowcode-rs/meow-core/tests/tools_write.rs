//! `WriteRunner` 的真写回放：在临时目录里真写、真改、真删、真移动、真打补丁，
//! 输出与 `fixtures/tool-write/node/*.json` 的 Node 录制逐字节比，
//! **请求之后的文件树**（目录清单 + 每个文件的原始字节）也必须与录制一致。
//!
//! 只回放挑选过的真实用例（全量 288 条矩阵在 `meow-tool-write/tests/contract.rs`）；
//! 这一层验的是 runner 边界：畸形参数字符串怎么落到 `Value`、`ToolOutcome` 的形状，
//! 以及写类工具不会被当成并发安全。

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde::Deserialize;
use serde_json::Value;

use meow_core::tools::{ToolCallInput, ToolRunner, run_batch};
use meow_core::tools_write::WriteRunner;

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../fixtures/tool-write");
const ROOT_PLACEHOLDER: &str = "<root>";

/// 挑选的用例：六个工具各 2–3 条，成功与失败路径都有。
const CASES: [&str; 18] = [
    "write-new-basic",
    "write-overwrite-bom-crlf",
    "write-outside-relative",
    "write-outside-allowed-relative",
    "edit-unique-exact",
    "edit-not-found-simple",
    "edit-not-unique-two",
    "multi-two-files",
    "multi-abort-not-found",
    "delete-basic",
    "delete-directory",
    "move-into-new-dir",
    "move-preserves-bytes",
    "move-overwrite-false-existing",
    "patch-add-simple",
    "patch-update-two-hunks",
    "patch-multi-second-fails-nothing-written",
    "patch-delete-simple",
];

const WRITE_TOOLS: [&str; 6] = [
    "write_file",
    "edit_file",
    "multi_edit",
    "delete_file",
    "move_file",
    "apply_patch",
];

// ---------------------------------------------------------------------------
// fixture 反序列化
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Table {
    cases: Vec<Case>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Case {
    name: String,
    tool: String,
    input: Value,
    allow_outside_workspace: bool,
    #[serde(default)]
    tree: TreeSpec,
    #[serde(default)]
    setup: Vec<Value>,
}

#[derive(Debug, Default, Deserialize)]
struct TreeSpec {
    #[serde(default)]
    dirs: Vec<String>,
    /// base64 字符串，或 `{"$fill":{"byte":0,"size":N}}`。
    #[serde(default)]
    files: BTreeMap<String, Value>,
}

#[derive(Debug, Deserialize)]
struct Recording {
    name: String,
    tool: String,
    result: RecordedResult,
    tree: RecordedTree,
}

#[derive(Debug, Deserialize)]
struct RecordedResult {
    output: String,
    ok: bool,
}

#[derive(Debug, Deserialize)]
struct RecordedTree {
    dirs: Vec<String>,
    files: BTreeMap<String, Value>,
}

// ---------------------------------------------------------------------------
// 铺盘与读盘
// ---------------------------------------------------------------------------

fn decode(spec: &Value) -> Vec<u8> {
    match spec {
        Value::String(text) => BASE64.decode(text).expect("fixture 的 base64 必须合法"),
        Value::Object(map) => {
            let fill = map
                .get("$fill")
                .unwrap_or_else(|| panic!("无法解析文件规格：{spec}"));
            let byte = fill["byte"].as_u64().expect("$fill.byte 必须是整数") as u8;
            let size = fill["size"].as_u64().expect("$fill.size 必须是整数") as usize;
            vec![byte; size]
        }
        other => panic!("无法解析文件规格：{other}"),
    }
}

fn materialize(root: &Path, spec: &TreeSpec) {
    for relative in &spec.dirs {
        std::fs::create_dir_all(root.join(relative)).expect("铺目录失败");
    }
    for (relative, content) in &spec.files {
        let target = root.join(relative);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).expect("铺父目录失败");
        }
        std::fs::write(&target, decode(content)).expect("铺文件失败");
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Tree {
    dirs: BTreeSet<String>,
    files: BTreeMap<String, Vec<u8>>,
}

fn read_tree(root: &Path) -> Tree {
    let mut tree = Tree::default();
    walk(root, "", &mut tree);
    tree
}

fn walk(dir: &Path, prefix: &str, tree: &mut Tree) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let relative = if prefix.is_empty() {
            name
        } else {
            format!("{prefix}/{name}")
        };
        let full = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            tree.dirs.insert(relative.clone());
            walk(&full, &relative, tree);
            continue;
        }
        tree.files
            .insert(relative, std::fs::read(&full).unwrap_or_default());
    }
}

/// 输入里的 `<root>` 换成真实路径（Node 录制前做了同样的替换）。
fn substitute(value: &Value, root: &str) -> Value {
    match value {
        Value::String(text) => Value::String(text.replace(ROOT_PLACEHOLDER, root)),
        Value::Array(items) => {
            Value::Array(items.iter().map(|item| substitute(item, root)).collect())
        }
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(key, item)| (key.clone(), substitute(item, root)))
                .collect(),
        ),
        other => other.clone(),
    }
}

// ---------------------------------------------------------------------------
// 临时目录守卫：即使 panic 也要把盘清干净
// ---------------------------------------------------------------------------

struct TempWorkspace {
    base: PathBuf,
}

impl TempWorkspace {
    fn new(tag: &str) -> Self {
        let base = std::env::temp_dir().join(format!(
            "meow-core-tools-write-{tag}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).expect("临时目录创建失败");
        Self { base }
    }

    /// 新建一个工作区并返回 realpath（Windows 的 Temp 常是 junction，路径比对要用真实路径）。
    fn fresh(&self, tag: &str) -> PathBuf {
        let dir = self.base.join(tag);
        std::fs::create_dir_all(&dir).expect("工作区创建失败");
        std::fs::canonicalize(&dir).expect("工作区规范化失败")
    }
}

impl Drop for TempWorkspace {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

// ---------------------------------------------------------------------------
// 回放
// ---------------------------------------------------------------------------

fn load_table() -> Table {
    let path = Path::new(FIXTURES).join("cases.json");
    let text = std::fs::read_to_string(&path).unwrap_or_else(|error| {
        panic!(
            "缺少 {}：{error}（先跑 `node scripts/rust-tool-write-contract.mjs write`）",
            path.display()
        )
    });
    serde_json::from_str(&text).expect("cases.json 解析失败")
}

fn load_recording(name: &str) -> Recording {
    let path = Path::new(FIXTURES)
        .join("node")
        .join(format!("{name}.json"));
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("缺少录制文件 {}：{error}", path.display()));
    serde_json::from_str(&text)
        .unwrap_or_else(|error| panic!("录制文件 {} 解析失败：{error}", path.display()))
}

fn call(name: &str, arguments: &str) -> ToolCallInput {
    ToolCallInput {
        id: format!("call-{name}"),
        name: name.to_owned(),
        arguments: arguments.to_owned(),
    }
}

fn replay_selected(table: &Table, temp: &TempWorkspace) -> Vec<String> {
    let mut failures: Vec<String> = Vec::new();
    let by_name: BTreeMap<&str, &Case> = table
        .cases
        .iter()
        .map(|case| (case.name.as_str(), case))
        .collect();

    for name in CASES {
        let Some(case) = by_name.get(name).copied() else {
            failures.push(format!("[{name}] cases.json 里没有这条用例"));
            continue;
        };
        if !case.setup.is_empty() {
            failures.push(format!("[{name}] 所选用例不应带 setup"));
            continue;
        }

        let root = temp.fresh(name);
        let root_text = meow_tool_write::io_error::strip_verbatim(&root.to_string_lossy());
        materialize(&root, &case.tree);
        meow_tool_write::read_state::reset();

        let runner = WriteRunner {
            workspace: root.clone(),
            allow_outside_workspace: case.allow_outside_workspace,
        };
        let input = substitute(&case.input, &root_text);
        let arguments = serde_json::to_string(&input).expect("用例输入必须可序列化");
        let outcome = runner.execute(&call(&case.tool, &arguments));

        let recording = load_recording(name);
        if recording.name != name || recording.tool != case.tool {
            failures.push(format!(
                "[{name}] 录制文件与用例表不一致：{} / {}",
                recording.name, recording.tool
            ));
        }

        let actual_output = outcome.output.replace(&root_text, ROOT_PLACEHOLDER);
        if actual_output != recording.result.output {
            failures.push(format!(
                "[{name}] output 不一致\n      Node: {:?}\n      Rust: {:?}",
                recording.result.output, actual_output
            ));
        }
        if outcome.ok != recording.result.ok {
            failures.push(format!(
                "[{name}] ok 不一致：Node {} / Rust {}",
                recording.result.ok, outcome.ok
            ));
        }
        if !outcome.images.is_empty() || !outcome.documents.is_empty() {
            failures.push(format!(
                "[{name}] 写类工具不应附带 images/documents：{} / {}",
                outcome.images.len(),
                outcome.documents.len()
            ));
        }

        let actual = read_tree(&root);
        let expected_dirs: BTreeSet<String> = recording.tree.dirs.into_iter().collect();
        if actual.dirs != expected_dirs {
            failures.push(format!(
                "[{name}] 目录清单不一致\n      Node: {expected_dirs:?}\n      Rust: {:?}",
                actual.dirs
            ));
        }

        let mut keys: BTreeSet<&str> = recording.tree.files.keys().map(String::as_str).collect();
        keys.extend(actual.files.keys().map(String::as_str));
        for key in keys {
            match (recording.tree.files.get(key), actual.files.get(key)) {
                (Some(expected), Some(actual_bytes)) => {
                    let expected_bytes = decode(expected);
                    if expected_bytes != *actual_bytes {
                        failures.push(format!(
                            "[{name}] 文件 {key} 内容不一致\n      Node: {expected_bytes:?}\n      Rust: {actual_bytes:?}"
                        ));
                    }
                }
                (Some(_), None) => failures.push(format!("[{name}] 文件 {key}：Rust 侧缺失")),
                (None, Some(_)) => failures.push(format!("[{name}] 文件 {key}：Rust 侧多出")),
                (None, None) => {}
            }
        }
    }

    failures
}

#[test]
fn selected_write_cases_replay_byte_for_byte() {
    let table = load_table();
    let temp = TempWorkspace::new("replay");
    let failures = replay_selected(&table, &temp);
    assert!(
        failures.is_empty(),
        "{} / {} 条用例不一致：\n{}",
        failures.len(),
        CASES.len(),
        failures.join("\n")
    );
}

#[test]
fn malformed_arguments_are_treated_as_an_empty_object() {
    let temp = TempWorkspace::new("malformed");
    for (index, name) in WRITE_TOOLS.iter().enumerate() {
        let broken_root = temp.fresh(&format!("{index}-broken"));
        let empty_root = temp.fresh(&format!("{index}-empty"));
        let null_root = temp.fresh(&format!("{index}-null"));

        let broken = WriteRunner::new(&broken_root).execute(&call(name, "{this is not json"));
        let empty = WriteRunner::new(&empty_root).execute(&call(name, "{}"));
        let null = WriteRunner::new(&null_root).execute(&call(name, "null"));

        assert_eq!(broken, empty, "{name}: 畸形 JSON 应等价于空对象");
        assert_eq!(
            null, empty,
            "{name}: null 应等价于空对象（Node 的 `input ?? {{}}`）"
        );
        assert_eq!(
            read_tree(&broken_root),
            read_tree(&empty_root),
            "{name}: 畸形参数的落盘结果应与空对象一致"
        );
    }
}

#[test]
fn write_tools_are_never_parallel_safe() {
    let temp = TempWorkspace::new("parallel");
    let runner = WriteRunner::new(&temp.base);
    for name in WRITE_TOOLS {
        assert!(!runner.is_parallel_safe(name), "{name} 不能进并发批");
    }
}

#[test]
fn a_batch_runs_writes_in_call_order() {
    let temp = TempWorkspace::new("batch");
    let root = temp.fresh("ws");
    let runner = WriteRunner::new(&root);
    let calls = [
        call("write_file", r#"{"path":"a.txt","content":"one\n"}"#),
        call(
            "edit_file",
            r#"{"path":"a.txt","oldString":"one","newString":"two"}"#,
        ),
        call("delete_file", r#"{"path":"a.txt"}"#),
    ];

    let outcomes = run_batch(&runner, &calls);
    assert!(
        outcomes.iter().all(|(_, outcome)| outcome.ok),
        "批里的写操作应全部成功：{outcomes:?}"
    );
    assert!(!root.join("a.txt").exists(), "最后一步应已删除 a.txt");
}

#[test]
fn the_runner_only_serves_write_tools() {
    let temp = TempWorkspace::new("domain");
    let runner = WriteRunner::new(&temp.base);
    // 只读工具归 ReadOnlyRunner；本例只钉住写执行器不会静默接单。
    let outcome = runner.execute(&call("read_file", "{}"));
    assert_eq!(outcome.output, "Unknown tool: read_file");
    assert!(!outcome.ok);
}
