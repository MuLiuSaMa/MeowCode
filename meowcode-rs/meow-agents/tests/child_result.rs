//! 契约：子 Agent 结果契约（`child_result`）与 Node 录制**逐字节**一致。
//!
//! - 录制：`node scripts/rust-child-result-contract.mjs record`
//!   → `meowcode-rs/fixtures/child-result/child-result-contract.json`；
//! - 只比 Node：`node scripts/rust-child-result-contract.mjs check`；
//! - 本文件比 Rust 与录制：常量文本、角色集合，以及 5 个导出函数在录制矩阵上的返回值。
//!
//! 录制里每个用例的 `result` 是 Node 的 `JSON.stringify` **原文**（字符串），
//! Rust 侧现算后同样序列化再比字节——键序、可选字段的省略、数字格式都藏不住。
//! 失败时报出首个差异的字节/字符位置与前后文。

use serde::Serialize;
use serde_json::Value;

use meow_agents::child_result::{
    BuildChildResultInput, CHILD_RESULT_ROLES, ChildResult, EVIDENCE_ROLES, HostObservations,
    build_child_result, merge_host_observations, normalize_child_result, render_child_result,
    validate_child_result,
};
use meow_agents::{AgentRole, CHILD_RESULT_CONTRACT};

const FIXTURE_JSON: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../fixtures/child-result/child-result-contract.json"
));

/// 录制里的全部 op：Rust 侧少实现一个、或录制多录一个，都会在这里炸出来。
const EXPECTED_OPS: [&str; 5] = [
    "normalizeChildResult",
    "mergeHostObservations",
    "validateChildResult",
    "buildChildResult",
    "renderChildResult",
];

/// 矩阵下限：低于这个数说明录制被削过。
const MIN_CASES: usize = 150;

fn fixture() -> Value {
    serde_json::from_str(FIXTURE_JSON).expect("fixture parses as JSON")
}

fn to_json<T: Serialize>(value: &T) -> String {
    serde_json::to_string(value).expect("value serializes")
}

/// 按 op 派发到对应的 Rust 函数；返回 `None` 表示录制里有 Rust 不认识的 op。
fn run_case(op: &str, input: &Value) -> Option<String> {
    Some(match op {
        "normalizeChildResult" => {
            let report = input["report"].as_str().expect("input.report is a string");
            to_json(&normalize_child_result(report))
        }
        "mergeHostObservations" => {
            let result: ChildResult =
                serde_json::from_value(input["result"].clone()).expect("input.result parses");
            let observations: HostObservations =
                serde_json::from_value(input["observations"].clone())
                    .expect("input.observations parses");
            to_json(&merge_host_observations(&result, &observations))
        }
        "validateChildResult" => {
            let role: AgentRole =
                serde_json::from_value(input["role"].clone()).expect("input.role parses");
            let result: ChildResult =
                serde_json::from_value(input["result"].clone()).expect("input.result parses");
            to_json(&validate_child_result(role, &result))
        }
        "buildChildResult" => {
            let parsed: BuildChildResultInput =
                serde_json::from_value(input.clone()).expect("buildChildResult input parses");
            match build_child_result(&parsed) {
                Some(result) => to_json(&result),
                // Node 返回 null：`JSON.stringify(null)` = "null"。
                None => "null".to_string(),
            }
        }
        "renderChildResult" => {
            let result: ChildResult =
                serde_json::from_value(input["result"].clone()).expect("input.result parses");
            to_json(&render_child_result(&result))
        }
        _ => return None,
    })
}

/// 逐字节比对两段文本；失败时报路径 + 首个差异位置与前后文。
#[track_caller]
fn assert_text_eq(path: &str, expected: &str, actual: &str) {
    if expected != actual {
        panic!(
            "`{path}` drifted from the Node recording; port the change and re-record with \
             `node scripts/rust-child-result-contract.mjs record`\n{}",
            describe_first_difference(expected, actual)
        );
    }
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

// ---------------------------------------------------------------------------
// 常量
// ---------------------------------------------------------------------------

#[test]
fn role_sets_match_in_insertion_order() {
    let constants = &fixture()["constants"];
    let roles: Vec<&str> = CHILD_RESULT_ROLES
        .iter()
        .map(|role| role.as_str())
        .collect();
    assert_text_eq(
        "constants.childResultRoles",
        constants["childResultRoles"].as_str().expect("string"),
        &to_json(&roles),
    );
    let evidence: Vec<&str> = EVIDENCE_ROLES.iter().map(|role| role.as_str()).collect();
    assert_text_eq(
        "constants.evidenceRoles",
        constants["evidenceRoles"].as_str().expect("string"),
        &to_json(&evidence),
    );
}

#[test]
fn contract_text_matches_byte_for_byte() {
    let constants = &fixture()["constants"];
    assert_text_eq(
        "constants.childResultContract",
        constants["childResultContract"].as_str().expect("string"),
        CHILD_RESULT_CONTRACT,
    );
}

// ---------------------------------------------------------------------------
// 覆盖度：录制被削 / op 改名都会先于字节比对报错
// ---------------------------------------------------------------------------

#[test]
fn case_counts_match_meta() {
    let fixture = fixture();
    let cases = fixture["cases"].as_array().expect("cases is an array");
    assert!(
        cases.len() >= MIN_CASES,
        "matrix has {} cases, expected at least {MIN_CASES}",
        cases.len()
    );
    assert_eq!(
        cases.len() as u64,
        fixture["meta"]["totalCases"].as_u64().expect("totalCases"),
        "meta.totalCases"
    );

    let mut actual = std::collections::BTreeMap::new();
    for case in cases {
        let op = case["op"].as_str().expect("op is a string");
        *actual.entry(op.to_string()).or_insert(0u64) += 1;
    }
    let expected = fixture["meta"]["caseCounts"]
        .as_object()
        .expect("meta.caseCounts is an object");
    let expected_ops: Vec<&str> = expected.keys().map(String::as_str).collect();
    assert_eq!(
        expected_ops, EXPECTED_OPS,
        "recorded ops (order matters: the recorder emits them in pipeline order)"
    );
    for (op, count) in expected {
        assert_eq!(
            actual.get(op).copied(),
            count.as_u64(),
            "case count for `{op}`"
        );
        assert!(count.as_u64().unwrap_or(0) > 0, "`{op}` must not be empty");
    }
}

#[test]
fn matrix_covers_every_role_and_every_invalid_reason() {
    let fixture = fixture();
    let cases = fixture["cases"].as_array().expect("cases is an array");

    // 13 个角色都要在 validate / build 里出现过。
    for role in fixture["meta"]["roles"].as_array().expect("meta.roles") {
        let name = role.as_str().expect("role name");
        let seen = cases.iter().any(|case| {
            matches!(
                case["op"].as_str(),
                Some("validateChildResult") | Some("buildChildResult")
            ) && case["input"]["role"].as_str() == Some(name)
        });
        assert!(seen, "no recorded case exercises role `{name}`");
    }

    // 8 条 fail-closed 规则都要至少命中一次。
    for reason in fixture["meta"]["invalidReasons"]
        .as_array()
        .expect("meta.invalidReasons")
    {
        let reason = reason.as_str().expect("reason string");
        let hit = cases.iter().any(|case| {
            case["result"]
                .as_str()
                .is_some_and(|result| result.contains(reason))
        });
        assert!(hit, "no recorded case produces `{reason}`");
    }
}

// ---------------------------------------------------------------------------
// 函数返回值
// ---------------------------------------------------------------------------

#[test]
fn recorded_cases_match() {
    let fixture = fixture();
    let cases = fixture["cases"].as_array().expect("cases is an array");
    for (index, case) in cases.iter().enumerate() {
        let op = case["op"].as_str().expect("op is a string");
        let name = case["name"].as_str().expect("name is a string");
        let expected = case["result"].as_str().expect("result is a string");
        let actual = run_case(op, &case["input"])
            .unwrap_or_else(|| panic!("case #{index} uses unknown op `{op}`"));
        assert_text_eq(&format!("{op}/{name}"), expected, &actual);
    }
}
