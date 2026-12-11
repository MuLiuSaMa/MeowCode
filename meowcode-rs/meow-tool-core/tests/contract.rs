//! 工具层共享基元的契约：`meowcode-rs/fixtures/tool-core/expected.json`
//! （`node scripts/rust-tool-core-contract.mjs record`）。
//!
//! 契约表按 `JSON.stringify` 的原文比（键序与可选字段缺省都是契约）；
//! 落盘部分比「返回的相对路径形状 + 文件内容 + 7 天清理」，文件名里的时间戳与随机后缀归一化。

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use meow_tool_core::{
    READ_MANY_MAX_PATHS, TOOL_OUTPUT_DIR, TOOL_OUTPUT_RETENTION_MS, builtin_tool_args,
    builtin_tool_contract, builtin_tool_contracts, is_parallel_safe_contract, persist_tool_output,
    persist_tool_output_bytes, sweep_tool_output,
};
use serde::Deserialize;
use serde_json::{Map, Value};

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../fixtures/tool-core");

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Expected {
    constants: Constants,
    contracts_text: String,
    contracts: Vec<ContractCase>,
    parallel_safe_undefined: bool,
    persist: Persist,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Constants {
    tool_output_dir: String,
    retention_ms: u64,
    read_many_max_paths: usize,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ContractCase {
    name: String,
    contract: Option<Value>,
    args: Option<Value>,
    parallel_safe: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Persist {
    text_path: String,
    text_content: String,
    binary_path: String,
    binary_content: String,
    old_gone: bool,
    fresh_kept: bool,
}

fn to_value<T: serde::Serialize>(value: &T) -> Value {
    serde_json::to_value(value).expect("契约值必须能序列化")
}

/// `.meowcode/tool-output/<tool>-<stamp>-<id>.log` → 把 stamp / id 换成占位符。
fn normalize(relative: &str, tool: &str) -> String {
    let prefix = format!("{TOOL_OUTPUT_DIR}/{tool}-");
    assert!(relative.starts_with(&prefix), "路径形状不对：{relative}");
    assert!(relative.ends_with(".log"), "扩展名不对：{relative}");
    let middle = &relative[prefix.len()..relative.len() - 4];
    let (stamp, id) = middle.rsplit_once('-').expect("文件名里应有随机后缀");
    assert_eq!(id.len(), 8, "随机后缀应是 8 位：{id}");
    assert!(
        id.chars().all(|c| c.is_ascii_hexdigit()),
        "后缀应是十六进制：{id}"
    );
    assert!(
        stamp.contains('T') && stamp.ends_with('Z'),
        "时间戳形状不对：{stamp}"
    );
    format!("{prefix}<stamp>-<id>.log")
}

fn temp_workspace(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "meow-tool-core-contract-{name}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn tool_contracts_match_node() {
    let expected: Expected = serde_json::from_str(
        &std::fs::read_to_string(Path::new(FIXTURES).join("expected.json"))
            .expect("fixtures/tool-core/expected.json 缺失：先跑 record"),
    )
    .expect("expected.json 必须能解析");

    assert_eq!(expected.constants.tool_output_dir, TOOL_OUTPUT_DIR);
    assert_eq!(expected.constants.retention_ms, TOOL_OUTPUT_RETENTION_MS);
    assert_eq!(expected.constants.read_many_max_paths, READ_MANY_MAX_PATHS);

    // 整表按 Node 的 JSON.stringify 原文比
    let mut table = Map::new();
    for (name, contract) in builtin_tool_contracts() {
        table.insert(name.to_owned(), to_value(&contract));
    }
    let actual_text = serde_json::to_string(&Value::Object(table)).unwrap();
    assert_eq!(
        actual_text, expected.contracts_text,
        "契约表与 Node 不一致（键序或字段缺省）"
    );

    for case in &expected.contracts {
        let contract = builtin_tool_contract(&case.name);
        assert_eq!(
            contract.as_ref().map(to_value),
            case.contract,
            "{} 的契约",
            case.name
        );
        assert_eq!(
            builtin_tool_args(&case.name).as_ref().map(to_value),
            case.args,
            "{} 的 args",
            case.name
        );
        assert_eq!(
            is_parallel_safe_contract(contract.as_ref()),
            case.parallel_safe,
            "{} 的并行资格",
            case.name
        );
    }
    assert!(!expected.parallel_safe_undefined);
    assert!(!is_parallel_safe_contract(None));
}

#[test]
fn tool_output_persistence_matches_node() {
    let expected: Expected = serde_json::from_str(
        &std::fs::read_to_string(Path::new(FIXTURES).join("expected.json"))
            .expect("fixtures/tool-core/expected.json 缺失：先跑 record"),
    )
    .expect("expected.json 必须能解析");
    let persist = &expected.persist;

    let workspace = temp_workspace("persist");
    let text_path = persist_tool_output(&workspace, "grep", "hello\n").unwrap();
    assert_eq!(normalize(&text_path, "grep"), persist.text_path);
    let text_file = workspace.join(text_path.replace('/', std::path::MAIN_SEPARATOR_STR));
    assert_eq!(
        std::fs::read_to_string(&text_file).unwrap(),
        persist.text_content
    );

    let binary_path = persist_tool_output_bytes(&workspace, "mcp", &[0, 159, 146, 150]).unwrap();
    assert_eq!(normalize(&binary_path, "mcp"), persist.binary_path);
    let binary_file = workspace.join(binary_path.replace('/', std::path::MAIN_SEPARATOR_STR));
    let encoded = base64(&std::fs::read(&binary_file).unwrap());
    assert_eq!(encoded, persist.binary_content);

    // 7 天清理：拨老一个文件，再 sweep
    let dir = workspace.join(".meowcode").join("tool-output");
    let old = dir.join("old.log");
    std::fs::write(&old, "x").unwrap();
    let eight_days_ago = SystemTime::now() - Duration::from_secs(8 * 24 * 60 * 60);
    std::fs::OpenOptions::new()
        .write(true)
        .open(&old)
        .unwrap()
        .set_modified(eight_days_ago)
        .unwrap();
    let fresh = dir.join("fresh.log");
    std::fs::write(&fresh, "y").unwrap();

    sweep_tool_output(&workspace);
    assert_eq!(!old.exists(), persist.old_gone, "超期文件");
    assert_eq!(fresh.exists(), persist.fresh_kept, "未超期文件");

    // 目录不存在时 sweep 不抛
    let empty = temp_workspace("empty");
    sweep_tool_output(&empty);

    let _ = std::fs::remove_dir_all(&workspace);
    let _ = std::fs::remove_dir_all(&empty);
}

fn base64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
        out.push(TABLE[(n >> 18) as usize & 63] as char);
        out.push(TABLE[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            TABLE[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}
