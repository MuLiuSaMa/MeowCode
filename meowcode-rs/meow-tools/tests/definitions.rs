//! 契约：`meow_tools::tool_definitions()` 的序列化结果与 Node 录制**逐字节**一致。
//!
//! - 录制：`node scripts/rust-tools-contract.mjs record`
//!   → `meowcode-rs/fixtures/tools/tool-definitions.json`（`JSON.stringify` 原样，无结尾换行）；
//! - 只比 Node：`node scripts/rust-tools-contract.mjs check`；
//! - 本文件比 Rust 与录制：两边任一漂移（改描述、换键序、加工具）都会在这里炸出来。

use serde_json::Value;

const FIXTURE_JSON: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../fixtures/tools/tool-definitions.json"
));
const META_JSON: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../fixtures/tools/tool-definitions.meta.json"
));

#[test]
fn serialized_definitions_match_the_node_recording() {
    let actual = serde_json::to_string(&meow_tools::tool_definitions())
        .expect("tool definitions serialize to JSON");
    if actual != FIXTURE_JSON {
        panic!(
            "tool definitions drifted from the Node recording; port the change and re-record with \
             `node scripts/rust-tools-contract.mjs record`\n{}",
            describe_first_difference(FIXTURE_JSON, &actual)
        );
    }
}

#[test]
fn tool_names_follow_the_node_order() {
    let fixture: Value = serde_json::from_str(FIXTURE_JSON).expect("fixture parses as JSON");
    let expected: Vec<&str> = fixture
        .as_array()
        .expect("fixture is a JSON array")
        .iter()
        .map(|definition| {
            definition["function"]["name"]
                .as_str()
                .expect("every fixture entry has function.name")
        })
        .collect();

    assert_eq!(meow_tools::tool_names(), expected);
    assert_eq!(meow_tools::tool_names().len(), 29);
}

/// 录制元数据（平台 / 数量 / 名字）也要对得上：数量变化时先提示「两边一起改」。
#[test]
fn recording_metadata_matches() {
    let meta: Value = serde_json::from_str(META_JSON).expect("meta parses as JSON");
    assert_eq!(meta["count"].as_u64(), Some(29), "fixture tool count");
    let recorded: Vec<&str> = meta["names"]
        .as_array()
        .expect("meta.names is a JSON array")
        .iter()
        .map(|name| name.as_str().expect("meta.names entries are strings"))
        .collect();
    assert_eq!(recorded, meow_tools::tool_names());
    // 本 crate 目前落的是 win32 形状（`run_command` 的 POSIX 变体留给调用方，见 crate 文档）；
    // 录制换平台时这条会先于字节比对给出原因。
    assert_eq!(
        meta["platform"].as_str(),
        Some("win32"),
        "the checked-in recording must come from win32 until the POSIX run_command variant is ported"
    );
}

/// 首个差异的字节偏移、字符序号（1 起）与两侧前后文（±60 字节，退到 UTF-8 字符边界）。
fn describe_first_difference(expected: &str, actual: &str) -> String {
    let expected_bytes = expected.as_bytes();
    let actual_bytes = actual.as_bytes();
    let common = expected_bytes
        .iter()
        .zip(actual_bytes)
        .take_while(|(expected_byte, actual_byte)| expected_byte == actual_byte)
        .count();
    // 前缀可能截断在多字节字符中间：按 lossy 解码计数，字符序号在纯 ASCII 区域精确。
    let char_position = String::from_utf8_lossy(&expected_bytes[..common])
        .chars()
        .count()
        + 1;
    format!(
        "first difference at byte {common} (character {char_position}, both 1-based)\n  \
         expected: …{}…\n  actual:   …{}…",
        context(expected, common),
        context(actual, common),
    )
}

fn context(text: &str, offset: usize) -> String {
    let bytes = text.as_bytes();
    if bytes.is_empty() {
        return String::new();
    }
    let mut start = offset.saturating_sub(60);
    while start > 0 && (bytes[start] & 0xc0) == 0x80 {
        start -= 1;
    }
    let mut end = (offset + 60).min(bytes.len());
    while end < bytes.len() && (bytes[end] & 0xc0) == 0x80 {
        end += 1;
    }
    text[start..end].to_string()
}
