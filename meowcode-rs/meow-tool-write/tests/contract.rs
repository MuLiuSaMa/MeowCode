//! 写类文件工具的契约回放：`meowcode-rs/fixtures/tool-write/`
//! （`node scripts/rust-tool-write-contract.mjs write|record`）。
//!
//! 每条用例在**全新的临时工作区**上重放：先按 `cases.json` 的 `tree` / `setup` 铺盘，
//! 再调 [`meow_tool_write::execute_tool`]，最后把 `ToolResult` 与**请求之后的文件树**
//! （每个文件的原始字节）和 Node 录下来的 `node/<name>.json` 逐字节比。
//!
//! 比对口径：
//! - 输出：把临时目录的绝对路径换回 `<root>`（io 错误文案里带绝对路径）；
//! - 文件：`$fill` 展开成同字节填充后按原始字节比，差异报**首个差异偏移**与两侧上下文；
//! - 读状态：每条用例开始前清空，保证「模型没读过任何文件」这个起点两边一致。
//!
//! 全量回放放在一个 `#[test]` 里顺序跑：`read_state` 是进程级全局表，并行用例会互相串味。

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde::Deserialize;
use serde_json::Value;

use meow_tool_write::{ToolRunOptions, execute_tool, io_error, read_state};

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../fixtures/tool-write");
const ROOT_PLACEHOLDER: &str = "<root>";
/// 报差异时两侧各展示多少字节上下文。
const CONTEXT_BYTES: usize = 24;
/// 一次最多报多少条失败，免得刷屏。
const MAX_REPORTED: usize = 8;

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
    setup: Vec<SetupOp>,
}

#[derive(Debug, Default, Deserialize)]
struct TreeSpec {
    #[serde(default)]
    dirs: Vec<String>,
    #[serde(default)]
    files: BTreeMap<String, FileSpec>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum FileSpec {
    Base64(String),
    Fill {
        #[serde(rename = "$fill")]
        fill: Fill,
    },
    Symlink {
        #[serde(rename = "$symlink")]
        target: String,
    },
}

#[derive(Debug, Deserialize)]
struct Fill {
    byte: u8,
    size: u64,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "camelCase")]
enum SetupOp {
    Chmod {
        path: String,
        #[serde(default)]
        mode: u32,
    },
    Mkdir {
        path: String,
    },
    RecordRead {
        path: String,
    },
    Write {
        path: String,
        base64: String,
    },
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
    files: BTreeMap<String, FileSpec>,
}

// ---------------------------------------------------------------------------
// 展开与铺盘
// ---------------------------------------------------------------------------

/// `{"$repeat":{"unit":…,"times":…}}` → 重复串；其余结构原样递归。
fn expand_input(value: &Value) -> Value {
    match value {
        Value::Array(items) => Value::Array(items.iter().map(expand_input).collect()),
        Value::Object(map) => {
            if let Some(Value::Object(spec)) = map.get("$repeat") {
                let unit = spec.get("unit").and_then(Value::as_str).unwrap_or("");
                let times = spec.get("times").and_then(Value::as_u64).unwrap_or(0);
                return Value::String(unit.repeat(times as usize));
            }
            Value::Object(
                map.iter()
                    .map(|(key, item)| (key.clone(), expand_input(item)))
                    .collect(),
            )
        }
        other => other.clone(),
    }
}

/// 输入里的 `<root>` 换成真实路径（Node 侧同样在序列化之前替换）。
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

fn decode(spec: &FileSpec) -> Vec<u8> {
    match spec {
        FileSpec::Base64(text) => BASE64.decode(text).expect("fixture 的 base64 必须合法"),
        FileSpec::Fill { fill } => vec![fill.byte; fill.size as usize],
        FileSpec::Symlink { .. } => Vec::new(),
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

fn apply_setup(root: &Path, case: &Case) {
    for op in &case.setup {
        match op {
            SetupOp::Chmod { path, mode } => {
                let target = root.join(path);
                let mut permissions = std::fs::metadata(&target)
                    .expect("chmod 目标不存在")
                    .permissions();
                // Windows 只有「只读」这一位有意义：写位全被剥掉就是只读
                permissions.set_readonly(mode & 0o222 == 0);
                std::fs::set_permissions(&target, permissions).expect("chmod 失败");
            }
            SetupOp::Mkdir { path } => {
                std::fs::create_dir_all(root.join(path)).expect("mkdir 失败");
            }
            SetupOp::RecordRead { path } => {
                // 必须走和工具同一条解析路径，否则键对不上（Rust 侧是 `\\?\` 扩展路径）
                let resolved =
                    meow_patch::resolve_tool_path(root, path, case.allow_outside_workspace)
                        .expect("recordRead 的路径必须能解析");
                read_state::record_read(&resolved);
            }
            SetupOp::Write { path, base64 } => {
                let target = root.join(path);
                if let Some(parent) = target.parent() {
                    std::fs::create_dir_all(parent).expect("setup 写盘的父目录创建失败");
                }
                std::fs::write(&target, BASE64.decode(base64).expect("base64"))
                    .expect("setup 写盘失败");
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 读回文件树
// ---------------------------------------------------------------------------

#[derive(Debug, PartialEq)]
enum Node {
    File(Vec<u8>),
    Symlink(String),
}

#[derive(Debug, Default)]
struct Tree {
    dirs: BTreeSet<String>,
    files: BTreeMap<String, Node>,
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
        if file_type.is_symlink() {
            let target = std::fs::read_link(&full)
                .map(|path| path.to_string_lossy().into_owned())
                .unwrap_or_default();
            tree.files.insert(relative, Node::Symlink(target));
            continue;
        }
        let bytes = std::fs::read(&full).unwrap_or_default();
        tree.files.insert(relative, Node::File(bytes));
    }
}

// ---------------------------------------------------------------------------
// 差异报告
// ---------------------------------------------------------------------------

/// 把一段字节渲染成「十六进制 + 可读文本」，模型之外的人也能一眼看出差在哪。
fn render_window(bytes: &[u8], start: usize, end: usize) -> String {
    let start = start.min(bytes.len());
    let end = end.min(bytes.len());
    let slice = &bytes[start..end];
    let hex = slice
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<Vec<_>>()
        .join(" ");
    let text: String = slice
        .iter()
        .map(|byte| {
            if (0x20..0x7f).contains(byte) {
                *byte as char
            } else {
                '.'
            }
        })
        .collect();
    format!("[{start}..{end}] {hex} |{text}|")
}

/// 首个差异偏移 + 两侧上下文。
fn first_difference(left: &[u8], right: &[u8]) -> Option<String> {
    let limit = left.len().min(right.len());
    let offset = (0..limit).find(|index| left[*index] != right[*index]);
    let offset = match offset {
        Some(offset) => offset,
        None if left.len() == right.len() => return None,
        // 长度不同但公共前缀一致：差异点就在短的那一侧末尾
        None => limit,
    };
    let start = offset.saturating_sub(CONTEXT_BYTES);
    let end = offset + CONTEXT_BYTES + 1;
    Some(format!(
        "首个差异偏移 {offset}（Node {} 字节 / Rust {} 字节）\n      Node: {}\n      Rust: {}",
        left.len(),
        right.len(),
        render_window(left, start, end),
        render_window(right, start, end),
    ))
}

// ---------------------------------------------------------------------------
// 临时目录守卫：即使 panic 也要把盘清干净
// ---------------------------------------------------------------------------

struct Workspace {
    base: PathBuf,
}

impl Workspace {
    fn new(tag: &str) -> Self {
        let base = std::env::temp_dir().join(format!(
            "meow-tool-write-replay-{tag}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).expect("临时目录创建失败");
        Self { base }
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        clear_readonly(&self.base);
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

/// 只读文件 / 目录会让 `remove_dir_all` 在 Windows 上失败，先把只读位放回去。
/// 把权限调回可写。Windows 上只有「只读」这一位；Unix 上要按 mode 还原，
/// 直接 `set_readonly(false)` 会把文件变成全局可写。
fn make_writable(permissions: &mut std::fs::Permissions) {
    // clippy 的 `permissions_set_readonly_false` 是给 Unix 用的告警；这里被 cfg 锁在
    // Windows 上，语义上就是「清掉只读属性」，不是「放开成全局可写」。
    #[cfg(windows)]
    #[allow(clippy::permissions_set_readonly_false)]
    permissions.set_readonly(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        permissions.set_mode(0o644);
    }
}

fn clear_readonly(path: &Path) {
    let Ok(entries) = std::fs::read_dir(path) else {
        return;
    };
    for entry in entries.flatten() {
        let full = entry.path();
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            clear_readonly(&full);
            continue;
        }
        if let Ok(metadata) = std::fs::metadata(&full) {
            let mut permissions = metadata.permissions();
            if permissions.readonly() {
                make_writable(&mut permissions);
                let _ = std::fs::set_permissions(&full, permissions);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 回放
// ---------------------------------------------------------------------------

fn normalize(text: &str, root: &str) -> String {
    text.replace(root, ROOT_PLACEHOLDER)
}

fn replay_case(case: &Case, base: &Path) -> Vec<String> {
    let mut failures: Vec<String> = Vec::new();

    let holder = base.join(&case.name);
    let root = holder.join("ws");
    std::fs::create_dir_all(&root).expect("工作区创建失败");
    // Node 的 `fs.realpath`：剥掉 Windows 的 `\\?\`，否则替换 `<root>` 匹配不上
    let canonical = std::fs::canonicalize(&root).expect("工作区规范化失败");
    let root_text = io_error::strip_verbatim(&canonical.to_string_lossy());

    // 必须在铺盘与 setup 之前清空：`recordRead` 是 setup 的一部分
    read_state::reset();
    materialize(&canonical, &case.tree);
    apply_setup(&canonical, case);

    let input = expand_input(&substitute(&case.input, &root_text));
    let result = execute_tool(
        &case.tool,
        Some(&input),
        &canonical,
        ToolRunOptions {
            allow_outside_workspace: case.allow_outside_workspace,
        },
    );

    let recording_path = Path::new(FIXTURES)
        .join("node")
        .join(format!("{}.json", case.name));
    let recording: Recording = serde_json::from_str(
        &std::fs::read_to_string(&recording_path)
            .unwrap_or_else(|error| panic!("缺少录制文件 {}：{error}", recording_path.display())),
    )
    .unwrap_or_else(|error| panic!("录制文件 {} 解析失败：{error}", recording_path.display()));

    if recording.name != case.name || recording.tool != case.tool {
        failures.push(format!(
            "录制文件与用例表不一致：{} / {}",
            recording.name, recording.tool
        ));
    }

    let actual_output = normalize(&result.output, &root_text);
    if actual_output != recording.result.output {
        failures.push(format!(
            "ToolResult.output 不一致\n      Node: {:?}\n      Rust: {:?}",
            recording.result.output, actual_output
        ));
    }
    if result.ok != recording.result.ok {
        failures.push(format!(
            "ToolResult.ok 不一致：Node {} / Rust {}",
            recording.result.ok, result.ok
        ));
    }

    let actual = read_tree(&canonical);
    let expected_dirs: BTreeSet<String> = recording.tree.dirs.iter().cloned().collect();
    if actual.dirs != expected_dirs {
        failures.push(format!(
            "目录清单不一致\n      Node: {:?}\n      Rust: {:?}",
            expected_dirs, actual.dirs
        ));
    }

    let mut keys: BTreeSet<&String> = recording.tree.files.keys().collect();
    keys.extend(actual.files.keys());
    for key in keys {
        let expected = recording.tree.files.get(key);
        let actual_node = actual.files.get(key);
        match (expected, actual_node) {
            (Some(FileSpec::Base64(_) | FileSpec::Fill { .. }), Some(Node::File(actual_bytes))) => {
                let expected_bytes = decode(expected.expect("上面已匹配"));
                if let Some(detail) = first_difference(&expected_bytes, actual_bytes) {
                    failures.push(format!("文件 {key} 内容不一致\n      {detail}"));
                }
            }
            (Some(FileSpec::Symlink { target }), Some(Node::Symlink(actual_target))) => {
                if target != actual_target {
                    failures.push(format!(
                        "软链接 {key} 目标不一致：Node {target:?} / Rust {actual_target:?}"
                    ));
                }
            }
            (Some(FileSpec::Symlink { target }), Some(Node::File(_))) => {
                failures.push(format!(
                    "{key}：Node 是软链接（→ {target}），Rust 是普通文件"
                ));
            }
            (Some(FileSpec::Base64(_) | FileSpec::Fill { .. }), Some(Node::Symlink(target))) => {
                failures.push(format!(
                    "{key}：Node 是普通文件，Rust 是软链接（→ {target}）"
                ));
            }
            (Some(_), None) => failures.push(format!("文件 {key}：Rust 侧缺失")),
            (None, Some(_)) => failures.push(format!("文件 {key}：Rust 侧多出")),
            (None, None) => {}
        }
    }

    clear_readonly(&holder);
    let _ = std::fs::remove_dir_all(&holder);
    failures
}

#[test]
fn every_recorded_write_tool_case_replays_byte_for_byte() {
    let table: Table = serde_json::from_str(
        &std::fs::read_to_string(Path::new(FIXTURES).join("cases.json"))
            .expect("缺少 cases.json，请先跑 `node scripts/rust-tool-write-contract.mjs write`"),
    )
    .expect("cases.json 解析失败");

    let workspace = Workspace::new("all");
    let mut failures: Vec<String> = Vec::new();
    for case in &table.cases {
        for failure in replay_case(case, &workspace.base) {
            failures.push(format!("[{}] {failure}", case.name));
        }
    }

    assert!(
        failures.is_empty(),
        "{} / {} 条用例不一致（只列前 {MAX_REPORTED} 条）：\n{}",
        failures.len(),
        table.cases.len(),
        failures
            .iter()
            .take(MAX_REPORTED)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    );
}

#[test]
fn the_matrix_covers_every_write_tool() {
    let table: Table = serde_json::from_str(
        &std::fs::read_to_string(Path::new(FIXTURES).join("cases.json")).expect("缺少 cases.json"),
    )
    .expect("cases.json 解析失败");

    assert!(
        table.cases.len() >= 200,
        "用例数应 ≥ 200，当前 {}",
        table.cases.len()
    );

    let mut by_tool: BTreeMap<&str, usize> = BTreeMap::new();
    for case in &table.cases {
        *by_tool.entry(case.tool.as_str()).or_insert(0) += 1;
    }
    for tool in [
        "write_file",
        "edit_file",
        "multi_edit",
        "delete_file",
        "move_file",
        "apply_patch",
    ] {
        let count = by_tool.get(tool).copied().unwrap_or(0);
        assert!(count >= 15, "{tool} 的用例太少：{count}");
    }

    // 每条用例都要有对应的录制文件，否则回放会 panic 在半路
    for case in &table.cases {
        let path = Path::new(FIXTURES)
            .join("node")
            .join(format!("{}.json", case.name));
        assert!(path.is_file(), "缺少录制文件 {}", path.display());
    }
}
