//! 插件数据落盘的契约：`meowcode-rs/fixtures/plugins/storage/` 的用例由 Node 真实实现录制
//! （`node scripts/rust-plugins-contract.mjs record`），这里逐条重放并**逐字节**比较
//! 操作结果与请求之后的文件树（`JSON.stringify(data, null, 2)` 的缩进、键序、无结尾换行）。
//!
//! 归一化只有临时根（数据文件里不会出现绝对路径，所以只要把读到的文件原样比）。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use meow_plugin::install::PluginData;
use meow_store::harness_document::node_json;
use serde::Deserialize;
use serde_json::Value;

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../fixtures/plugins/storage");

#[derive(Deserialize)]
struct Table {
    cases: Vec<Case>,
}

#[derive(Deserialize)]
struct Case {
    name: String,
    #[serde(rename = "pluginId")]
    plugin_id: String,
    #[serde(default)]
    tree: BTreeMap<String, String>,
    ops: Vec<Op>,
}

#[derive(Deserialize)]
struct Op {
    op: String,
    key: String,
    #[serde(default)]
    value: Value,
}

#[derive(Deserialize)]
struct Recording {
    results: Value,
    tree: BTreeMap<String, String>,
}

fn load_recording(name: &str) -> Recording {
    let path = Path::new(FIXTURES)
        .join("node")
        .join(format!("{name}.json"));
    let text = std::fs::read_to_string(&path).unwrap_or_else(|error| {
        panic!(
            "{} is missing ({error}): run `node scripts/rust-plugins-contract.mjs record`",
            path.display()
        )
    });
    serde_json::from_str(&text).expect("recording must parse")
}

fn materialize(root: &Path, tree: &BTreeMap<String, String>) {
    for (relative, content) in tree {
        let file = root.join(relative);
        if let Some(parent) = file.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&file, content).unwrap();
    }
}

fn read_tree(root: &Path) -> BTreeMap<String, String> {
    let base = root.join(".meowcode").join("plugin-data");
    let mut out = BTreeMap::new();
    let Ok(entries) = std::fs::read_dir(&base) else {
        return out;
    };
    let mut names: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .collect();
    names.sort();
    for file in names {
        let name = file.file_name().unwrap().to_string_lossy().into_owned();
        out.insert(
            format!(".meowcode/plugin-data/{name}"),
            std::fs::read_to_string(&file).unwrap(),
        );
    }
    out
}

#[test]
fn storage_files_match_the_node_recording() {
    let table: Table = serde_json::from_str(
        &std::fs::read_to_string(Path::new(FIXTURES).join("cases.json"))
            .expect("fixtures/plugins/storage/cases.json is missing: run the contract script"),
    )
    .expect("cases.json must parse");
    assert!(table.cases.len() >= 8, "the case table looks truncated");

    let mut failures = Vec::new();
    for case in &table.cases {
        if let Err(error) = run_case(case) {
            failures.push(format!("{}: {error}", case.name));
        }
    }
    assert!(
        failures.is_empty(),
        "{} of {} cases differ:\n{}",
        failures.len(),
        table.cases.len(),
        failures.join("\n")
    );
}

fn run_case(case: &Case) -> Result<(), String> {
    let root = std::env::temp_dir().join(format!(
        "meow-plugin-storage-{}-{}",
        std::process::id(),
        case.name.replace('.', "-")
    ));
    let _ = std::fs::remove_dir_all(&root);
    materialize(&root, &case.tree);

    let mut storage = PluginData::open(&root, &case.plugin_id);
    let mut results = Vec::new();
    for op in &case.ops {
        match op.op.as_str() {
            "get" => {
                let mut map = serde_json::Map::new();
                map.insert("op".to_owned(), Value::String("get".to_owned()));
                match storage.get(&op.key) {
                    Some(value) => {
                        map.insert("found".to_owned(), Value::Bool(true));
                        map.insert("value".to_owned(), value);
                    }
                    None => {
                        map.insert("found".to_owned(), Value::Bool(false));
                    }
                }
                results.push(Value::Object(map));
            }
            "set" => {
                storage
                    .set(&op.key, op.value.clone())
                    .map_err(|error| format!("set failed: {error}"))?;
                let mut map = serde_json::Map::new();
                map.insert("op".to_owned(), Value::String("set".to_owned()));
                results.push(Value::Object(map));
            }
            "delete" => {
                storage
                    .delete(&op.key)
                    .map_err(|error| format!("delete failed: {error}"))?;
                let mut map = serde_json::Map::new();
                map.insert("op".to_owned(), Value::String("delete".to_owned()));
                results.push(Value::Object(map));
            }
            other => return Err(format!("unknown op: {other}")),
        }
    }
    let tree = read_tree(&root);
    let _ = std::fs::remove_dir_all(&root);

    let recording = load_recording(&case.name);
    let actual_results = node_json(&Value::Array(results), None);
    let expected_results = node_json(&recording.results, None);
    if actual_results != expected_results {
        return Err(format!(
            "results differ:\n  node: {expected_results}\n  rust: {actual_results}"
        ));
    }
    if tree != recording.tree {
        return Err(format!(
            "tree differs:\n  node: {:?}\n  rust: {tree:?}",
            recording.tree
        ));
    }
    Ok(())
}
