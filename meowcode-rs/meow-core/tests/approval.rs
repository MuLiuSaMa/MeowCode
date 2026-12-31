//! 审批预览 diff 的契约测试。
//!
//! `meowcode-rs/fixtures/approval/preview/` 由 Node 录制：
//!
//!   node scripts/rust-approval-contract.mjs write
//!   node scripts/rust-approval-contract.mjs record
//!
//! 每条用例给一棵工作树 + 工具入参，录的是 `previewDiff(tool, input, workspace)` 的
//! 返回原文（`undefined` 记 `null`）。这里逐条跑 [`preview_diff`]，按字节比对。

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use meow_core::approval::{
    ApprovalDecision, ApprovalRequest, DENIAL_GUIDANCE, approval_required_event,
    approval_resolved_event, denial_output, preview_diff,
};

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../fixtures/approval/preview");

fn fixtures_dir() -> PathBuf {
    PathBuf::from(FIXTURES)
}

fn read_json(path: &Path) -> Value {
    let text = std::fs::read_to_string(path)
        .unwrap_or_else(|error| panic!("读不到 {}: {error}", path.display()));
    serde_json::from_str(&text)
        .unwrap_or_else(|error| panic!("{} 不是合法 JSON: {error}", path.display()))
}

struct PreviewCase {
    name: String,
    tool: String,
    input: Value,
    allow_outside_workspace: bool,
    dirs: Vec<String>,
    files: Vec<(String, String)>,
}

fn load_cases() -> Vec<PreviewCase> {
    let document = read_json(&fixtures_dir().join("cases.json"));
    let cases = document["cases"]
        .as_array()
        .expect("preview/cases.json 必须有 cases 数组");
    cases
        .iter()
        .map(|case| {
            let tree = &case["tree"];
            let dirs = tree["dirs"]
                .as_array()
                .map(|items| {
                    items
                        .iter()
                        .map(|item| item.as_str().expect("dirs 必须是字符串").to_owned())
                        .collect()
                })
                .unwrap_or_default();
            let files = tree["files"]
                .as_object()
                .map(|map| {
                    map.iter()
                        .map(|(name, content)| {
                            (
                                name.clone(),
                                content.as_str().expect("文件内容必须是字符串").to_owned(),
                            )
                        })
                        .collect()
                })
                .unwrap_or_default();
            PreviewCase {
                name: case["name"].as_str().expect("name 缺失").to_owned(),
                tool: case["tool"].as_str().expect("tool 缺失").to_owned(),
                input: case["input"].clone(),
                allow_outside_workspace: case["allowOutsideWorkspace"].as_bool().unwrap_or(false),
                dirs,
                files,
            }
        })
        .collect()
}

fn recording(name: &str) -> Value {
    read_json(&fixtures_dir().join("node").join(format!("{name}.json")))
}

fn temp_workspace(tag: &str, name: &str) -> PathBuf {
    let root =
        std::env::temp_dir().join(format!("meow-approval-{}-{tag}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("建工作区失败");
    // 工作区可能落在 junction 上；基准取真实路径，与 Node 的递归 realpath 同口径
    std::fs::canonicalize(&root).expect("工作区 realpath 失败")
}

fn materialize(root: &Path, case: &PreviewCase) {
    for dir in &case.dirs {
        std::fs::create_dir_all(root.join(dir)).expect("建目录失败");
    }
    for (name, content) in &case.files {
        let file = root.join(name);
        if let Some(parent) = file.parent() {
            std::fs::create_dir_all(parent).expect("建父目录失败");
        }
        std::fs::write(&file, content.as_bytes()).expect("写 fixture 文件失败");
    }
}

/// 录制里的 `null` 对应 Rust 的 `None`；`<root>` 换回本次的临时工作区。
fn expected_text(recorded: &Value, root: &Path) -> Option<String> {
    recorded["resultText"]
        .as_str()
        .map(|text| text.replace("<root>", &root.to_string_lossy()))
}

fn run_case(tag: &str, case: &PreviewCase) -> (Option<String>, Option<String>) {
    assert!(
        !case.allow_outside_workspace,
        "{}: 预览签名没有 allowOutsideWorkspace",
        case.name
    );
    let root = temp_workspace(tag, &case.name);
    materialize(&root, case);
    let expected = expected_text(&recording(&case.name), &root);
    let actual = preview_diff(&case.tool, &case.input, &root);
    let _ = std::fs::remove_dir_all(&root);
    (actual, expected)
}

#[test]
fn preview_diffs_match_node_recordings() {
    let cases = load_cases();
    assert!(
        !cases.is_empty(),
        "preview/cases.json 是空的：先跑 write + record"
    );
    for case in &cases {
        let (actual, expected) = run_case("contract", case);
        assert_eq!(actual, expected, "{} 与 Node 录制不一致", case.name);
    }
}

#[test]
fn every_write_tool_has_a_recording() {
    let cases = load_cases();
    for tool in [
        "write_file",
        "edit_file",
        "multi_edit",
        "delete_file",
        "move_file",
        "apply_patch",
    ] {
        let count = cases.iter().filter(|case| case.tool == tool).count();
        assert!(count > 0, "{tool} 没有预览用例");
    }
    let recorded = std::fs::read_dir(fixtures_dir().join("node"))
        .expect("读不到 preview/node")
        .count();
    assert_eq!(
        recorded,
        cases.len(),
        "preview/node 与 cases.json 条数不一致"
    );
}

#[test]
fn failed_previews_stay_empty() {
    // 失败 / 拒绝路径：读不到文件、匹配不上、参数非法 → 没有预览（Node 返回 undefined）
    let cases = load_cases();
    let looked_up = |name: &str| {
        cases
            .iter()
            .find(|case| case.name == name)
            .unwrap_or_else(|| panic!("缺少用例 {name}"))
    };
    for name in [
        "edit-missing-file",
        "edit-not-found",
        "edit-not-unique",
        "edit-no-change",
        "multi-invalid-empty-edits",
        "multi-invalid-missing-path",
        "delete-empty-path",
        "move-empty-from",
        "patch-invalid",
        "patch-missing-file",
        "write-content-null",
    ] {
        let case = looked_up(name);
        let (actual, expected) = run_case("failed", case);
        assert_eq!(actual, None, "{name} 应当没有预览");
        assert_eq!(expected, None, "{name} 的录制应当是 null");
    }
}

#[test]
fn approval_events_carry_the_recorded_preview() {
    let cases = load_cases();
    for tool in [
        "edit_file",
        "multi_edit",
        "delete_file",
        "move_file",
        "apply_patch",
    ] {
        let case = cases
            .iter()
            .find(|case| case.tool == tool && recording(&case.name)["resultText"].is_string())
            .unwrap_or_else(|| panic!("{tool} 缺少带 diff 的用例"));
        let (diff, _) = run_case("events", case);
        let diff = diff.expect("该用例应当有 diff");

        let request = ApprovalRequest {
            call_id: "call_1".to_owned(),
            session_id: "session_1".to_owned(),
            workspace: Some("<root>".to_owned()),
            tool: tool.to_owned(),
            input: case.input.clone(),
            diff: Some(diff.clone()),
            risk: None,
            stale: false,
            hook_reason: None,
            sandbox_escape: None,
            parent_session_id: None,
            agent_id: None,
            agent_description: None,
        };
        let event = approval_required_event(&request, Some(&diff));
        let value = serde_json::to_value(&event).expect("事件必须能序列化");
        assert_eq!(value["type"], "approval_required");
        assert_eq!(value["tool"], tool);
        assert_eq!(
            value["diff"], diff,
            "{tool} 的事件 diff 必须与预览逐字节一致"
        );

        let denied = ApprovalDecision::Denied {
            feedback: Some("nope".to_owned()),
        };
        let resolved = approval_resolved_event("session_1", "call_1", &denied);
        let resolved = serde_json::to_value(&resolved).expect("事件必须能序列化");
        assert_eq!(resolved["type"], "approval_resolved");
        assert_eq!(resolved["approved"], false);
        assert_eq!(resolved["feedback"], "nope");
    }

    assert_eq!(
        denial_output(&ApprovalDecision::Denied {
            feedback: Some("nope".to_owned()),
        }),
        format!("User denied this tool call. Reason: nope{DENIAL_GUIDANCE}")
    );
    assert_eq!(
        denial_output(&ApprovalDecision::Denied { feedback: None }),
        format!("User denied this tool call.{DENIAL_GUIDANCE}")
    );
}

#[test]
fn unknown_tools_and_blank_inputs_have_no_preview() {
    let root = temp_workspace("unknown", "blank");
    assert!(preview_diff("read_file", &json!({}), &root).is_none());
    assert!(preview_diff("delete_file", &json!({}), &root).is_none());
    assert!(preview_diff("move_file", &json!({ "from": "a" }), &root).is_none());
    let _ = std::fs::remove_dir_all(&root);
}
