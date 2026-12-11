//! `admit` 工具定义的逐字节契约（`fixtures/governance/workflow/admit-definition.json`）。
//!
//! Node 的 `admitToolDefinition` 是纯导出（`tools.ts:956`），录制脚本
//! `scripts/rust-governance-workflow-contract.mjs record-admit` 直接落盘它的
//! `JSON.stringify` 原文；这里比 Rust 的 [`meow_core::governance::admit_tool_definition`]
//! 序列化后的字节（键序即契约——工具目录是逐字节发出去的）。

use std::path::PathBuf;

use meow_core::governance::admit_tool_definition;

fn fixture() -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("fixtures")
        .join("governance")
        .join("workflow")
        .join("admit-definition.json");
    std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("读不到 {}：{error}", path.display()))
}

#[test]
fn admit_definition_is_byte_identical_to_node() {
    let recorded = fixture();
    let produced = serde_json::to_string(&admit_tool_definition()).expect("serialize");
    assert_eq!(
        produced,
        recorded.trim_end_matches('\n'),
        "admit 定义与 Node 录制不一致；改过 tools.ts 的 admitToolDefinition 后重跑\n\
         `node scripts/rust-governance-workflow-contract.mjs record-admit`"
    );
}
