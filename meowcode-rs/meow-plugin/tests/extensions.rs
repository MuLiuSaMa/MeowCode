//! 宿主契约：`meowcode-rs/fixtures/extensions/` 的 45 条用例由 Node 真实实现录制
//! （`node scripts/rust-extensions-contract.mjs record`），这里逐条重放并**逐字节**比较
//! `serde_json` 的紧凑输出（`preserve_order` 保留键序，所以键序也是断言的一部分）、落盘后
//! 的文件树（含文件内容）、`onSkillCreated` 次数与 `onPluginsChanged` 的入参序列。
//!
//! 唯一的归一化是临时根与 ISO 时间戳：录制里是 `<root>` / `<ts>` 占位符 + 正斜杠，
//! 重放时把真实根目录的两种写法换回占位符（只在字符串确实以根开头时），时间戳用固定
//! 时钟产生后再换成 `<ts>`。其余字符（错误文案、正文、manifest 缩进）原样比对。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::{Map, Value};

use meow_plugin::extensions::{ExtensionHooks, ExtensionHost, PluginRefresh};

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../fixtures/extensions");
const ROOT_PLACEHOLDER: &str = "<root>";
const TS_PLACEHOLDER: &str = "<ts>";
const FIXED_NOW: &str = "2026-01-01T00:00:00.000Z";

#[derive(Deserialize)]
struct Table {
    cases: Vec<Case>,
}

#[derive(Deserialize, Clone)]
struct Case {
    name: String,
    op: String,
    #[serde(default)]
    input: Value,
    #[serde(default)]
    tree: BTreeMap<String, String>,
    #[serde(default)]
    dirs: Vec<String>,
    #[serde(default)]
    reload: Vec<Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Recording {
    result: String,
    tree: BTreeMap<String, String>,
    skill_calls: u32,
    reload_ids: Vec<String>,
}

struct Recorder {
    reloads: Vec<Value>,
    reload_ids: Vec<String>,
    skill_calls: u32,
}

impl Recorder {
    fn new(reloads: &[Value]) -> Self {
        Self {
            reloads: reloads.to_vec(),
            reload_ids: Vec::new(),
            skill_calls: 0,
        }
    }
}

impl ExtensionHooks for Recorder {
    fn on_skill_created(&mut self) {
        self.skill_calls += 1;
    }

    fn on_plugins_changed(&mut self, id: &str) -> Result<PluginRefresh, String> {
        self.reload_ids.push(id.to_owned());
        let scripted = if self.reloads.is_empty() {
            Value::Null
        } else {
            self.reloads.remove(0)
        };
        if let Some(message) = scripted.get("throw").and_then(Value::as_str) {
            return Err(message.to_owned());
        }
        Ok(PluginRefresh {
            tool_names: scripted
                .get("toolNames")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default(),
            error: scripted
                .get("error")
                .and_then(Value::as_str)
                .map(str::to_owned),
        })
    }

    fn now_iso(&mut self) -> String {
        FIXED_NOW.to_owned()
    }
}

#[test]
fn extension_host_matches_the_node_recording_byte_for_byte() {
    let table = load_table();
    assert!(
        table.cases.len() >= 40,
        "fixtures 少于 40 条：{}",
        table.cases.len()
    );

    for (index, case) in table.cases.iter().enumerate() {
        let recorded = load_recording(&case.name);
        let root = fresh_root(index);
        materialize(&root, case);

        let result = {
            let mut hooks = Recorder::new(&case.reload);
            let value = {
                let mut host = ExtensionHost::new(&root, &mut hooks);
                match case.op.as_str() {
                    "skill" => host.create_skill(&case.input),
                    "plugin" => host.create_plugin(&case.input),
                    other => panic!("未知 op {other}（{}）", case.name),
                }
            };
            assert_eq!(
                hooks.skill_calls, recorded.skill_calls,
                "onSkillCreated 次数不符（{}）",
                case.name
            );
            assert_eq!(
                hooks.reload_ids, recorded.reload_ids,
                "onPluginsChanged 入参不符（{}）",
                case.name
            );
            value
        };

        let actual = normalize_json(&serde_json::to_string(&result).unwrap(), &root);
        let expected = normalize_json(&recorded.result, &root);
        assert_eq!(actual, expected, "结果不符（{}）", case.name);

        let tree = collect_tree(&root)
            .into_iter()
            .map(|(path, content)| (path, normalize_timestamps(&content)))
            .collect::<BTreeMap<_, _>>();
        assert_eq!(tree, recorded.tree, "文件树不符（{}）", case.name);

        let _ = std::fs::remove_dir_all(&root);
    }
}

fn load_table() -> Table {
    let raw = std::fs::read_to_string(format!("{FIXTURES}/cases.json")).expect("读 cases.json");
    serde_json::from_str(&raw).expect("解析 cases.json")
}

fn load_recording(name: &str) -> Recording {
    let raw = std::fs::read_to_string(format!("{FIXTURES}/node/{name}.json"))
        .unwrap_or_else(|error| panic!("读录制 {name}：{error}"));
    serde_json::from_str(&raw).unwrap_or_else(|error| panic!("解析录制 {name}：{error}"))
}

fn fresh_root(index: usize) -> PathBuf {
    let root = std::env::temp_dir().join(format!("meow-ext-rs-{}-{index}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("建临时根");
    root
}

fn materialize(root: &Path, case: &Case) {
    for dir in &case.dirs {
        std::fs::create_dir_all(root.join(dir)).expect("建目录");
    }
    for (rel, content) in &case.tree {
        let target = root.join(rel);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).expect("建父目录");
        }
        std::fs::write(target, content).expect("写 fixture 文件");
    }
}

fn collect_tree(root: &Path) -> BTreeMap<String, String> {
    let mut files = BTreeMap::new();
    walk(root, "", &mut files);
    files
}

fn walk(dir: &Path, prefix: &str, files: &mut BTreeMap<String, String>) {
    let mut entries = std::fs::read_dir(dir)
        .expect("读目录")
        .map(|entry| entry.expect("目录项"))
        .collect::<Vec<_>>();
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let name = entry.file_name().to_string_lossy().into_owned();
        let rel = if prefix.is_empty() {
            name
        } else {
            format!("{prefix}/{name}")
        };
        let path = entry.path();
        if entry.file_type().expect("文件类型").is_dir() {
            walk(&path, &rel, files);
        } else {
            let content = std::fs::read_to_string(&path).unwrap_or_default();
            files.insert(rel, content);
        }
    }
}

/// 解析结果 JSON，只归一化字符串值（键序由 `serde_json` 的 `preserve_order` 保住）。
fn normalize_json(raw: &str, root: &Path) -> String {
    let parsed: Value = serde_json::from_str(raw).expect("结果不是合法 JSON");
    serde_json::to_string(&normalize_value(&parsed, root)).expect("序列化结果")
}

fn normalize_value(value: &Value, root: &Path) -> Value {
    match value {
        Value::String(text) => Value::String(normalize_string(text, root)),
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| normalize_value(item, root))
                .collect(),
        ),
        Value::Object(fields) => {
            let mut out = Map::new();
            for (key, item) in fields {
                out.insert(key.clone(), normalize_value(item, root));
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

fn normalize_string(text: &str, root: &Path) -> String {
    let native = root.to_string_lossy();
    let forward = native.replace('\\', "/");
    let replaced = if let Some(rest) = text.strip_prefix(native.as_ref()) {
        format!("{ROOT_PLACEHOLDER}{}", rest.replace('\\', "/"))
    } else if let Some(rest) = text.strip_prefix(forward.as_str()) {
        format!("{ROOT_PLACEHOLDER}{rest}")
    } else {
        text.to_owned()
    };
    normalize_timestamps(&replaced)
}

fn normalize_timestamps(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut index = 0;
    while index < bytes.len() {
        if let Some(length) = iso_timestamp_len(&bytes[index..]) {
            out.push_str(TS_PLACEHOLDER);
            index += length;
        } else {
            let character = text[index..].chars().next().expect("字符边界");
            out.push(character);
            index += character.len_utf8();
        }
    }
    out
}

/// `\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\.\d{3}Z` 的定长匹配。
fn iso_timestamp_len(bytes: &[u8]) -> Option<usize> {
    const PATTERN: &[u8] = b"dddd-dd-ddTdd:dd:dd.dddZ";
    (bytes.len() >= PATTERN.len()).then_some(())?;
    for (expected, actual) in PATTERN.iter().zip(bytes) {
        if *expected == b'd' {
            if !actual.is_ascii_digit() {
                return None;
            }
        } else if expected != actual {
            return None;
        }
    }
    Some(PATTERN.len())
}
