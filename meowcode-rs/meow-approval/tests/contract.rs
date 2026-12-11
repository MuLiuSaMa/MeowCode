//! 审批规则 / 命令策略 / 命令风险的契约重放。
//!
//! `meowcode-rs/fixtures/approval/` 的用例由 Node 录制
//! （`node scripts/rust-approval-contract.mjs record`），这里逐条重放并比对
//! `JSON.stringify` 的**原文**——判定结果的键序与数字写法本身也是契约，
//! 逐字段比较会把「键序变了」这种回归漏掉。
//!
//! 平台分支：`toRulePath` 用例带 `platform`，录制时 Node 侧的 `node:path`
//! 被换成 `path.win32` / `path.posix` 各录一组。

use std::path::{Path, PathBuf};

use meow_approval::{
    ApprovalRule, ApprovalRuleMatchInput, CommandPolicy, CommandPolicyDecision, CommandRisk,
    Platform, assess_command_risk, command_prefix, empty_command_policy, is_file_deletion_command,
    match_approval_rule, match_command_policy, parse_command_policy, to_rule_path,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../fixtures/approval");

#[derive(Deserialize)]
struct CaseTable {
    cases: Vec<Case>,
}

#[derive(Deserialize)]
struct Case {
    name: String,
    #[serde(rename = "fn")]
    function: String,
    #[serde(default)]
    args: Vec<Value>,
    #[serde(default)]
    platform: Option<String>,
}

#[derive(Deserialize)]
struct Recording {
    #[serde(rename = "resultText")]
    result_text: Option<String>,
    throws: bool,
}

/// 重放结果：`None` 表示 Node 侧返回 `undefined`（录成 `resultText: null`）。
enum Outcome {
    Value(Option<String>),
    Thrown,
}

#[derive(Serialize)]
struct Combined<'a> {
    approval: Option<&'a ApprovalRule>,
    policy: Option<CommandPolicyDecision>,
    risk: Option<CommandRisk>,
}

fn fixtures_dir() -> PathBuf {
    Path::new(FIXTURES).to_path_buf()
}

fn text(value: &impl Serialize) -> String {
    serde_json::to_string(value).expect("契约值必须能序列化")
}

fn arg_str(case: &Case, index: usize) -> &str {
    case.args
        .get(index)
        .and_then(Value::as_str)
        .unwrap_or_else(|| panic!("{}：args[{index}] 不是字符串", case.name))
}

fn from_arg<T: serde::de::DeserializeOwned>(case: &Case, index: usize) -> T {
    serde_json::from_value(
        case.args
            .get(index)
            .cloned()
            .unwrap_or_else(|| panic!("{}：缺 args[{index}]", case.name)),
    )
    .unwrap_or_else(|error| panic!("{}：args[{index}] 解析失败：{error}", case.name))
}

fn compute(case: &Case) -> Outcome {
    match case.function.as_str() {
        "commandPrefix" => {
            let value = command_prefix(arg_str(case, 0));
            Outcome::Value(value.as_ref().map(text))
        }
        "matchApprovalRule" => {
            let rules: Vec<ApprovalRule> = from_arg(case, 0);
            let input: ApprovalRuleMatchInput = from_arg(case, 1);
            let hit = match_approval_rule(&rules, &input);
            Outcome::Value(hit.map(text))
        }
        "toRulePath" => {
            let platform = Platform::parse(case.platform.as_deref().unwrap_or("win32"))
                .unwrap_or_else(|| panic!("{}：未知平台", case.name));
            Outcome::Value(Some(text(&to_rule_path(
                arg_str(case, 0),
                arg_str(case, 1),
                platform,
            ))))
        }
        "emptyCommandPolicy" => Outcome::Value(Some(text(&empty_command_policy()))),
        "parseCommandPolicy" => match parse_command_policy(arg_str(case, 0)) {
            Ok(policy) => Outcome::Value(Some(text(&policy))),
            Err(_) => Outcome::Thrown,
        },
        "matchCommandPolicy" => {
            let policy: CommandPolicy = from_arg(case, 0);
            let decision = match_command_policy(&policy, arg_str(case, 1));
            Outcome::Value(decision.as_ref().map(text))
        }
        "isFileDeletionCommand" => {
            Outcome::Value(Some(text(&is_file_deletion_command(arg_str(case, 0)))))
        }
        "assessCommandRisk" => {
            let risk = assess_command_risk(arg_str(case, 0));
            Outcome::Value(risk.as_ref().map(text))
        }
        "combined" => {
            let rules: Vec<ApprovalRule> = from_arg(case, 0);
            let policy: CommandPolicy = from_arg(case, 1);
            let tool = arg_str(case, 2);
            let command = arg_str(case, 3);
            let input = ApprovalRuleMatchInput {
                tool: tool.to_owned(),
                command: Some(command.to_owned()),
                targets: None,
            };
            let combined = Combined {
                approval: match_approval_rule(&rules, &input),
                policy: match_command_policy(&policy, command),
                risk: assess_command_risk(command),
            };
            Outcome::Value(Some(text(&combined)))
        }
        other => panic!("{}：未知函数 {other}", case.name),
    }
}

fn run_case(case: &Case) -> Result<(), String> {
    let recording_path = fixtures_dir()
        .join("node")
        .join(format!("{}.json", case.name));
    let recording: Recording = serde_json::from_str(
        &std::fs::read_to_string(&recording_path).unwrap_or_else(|error| {
            panic!("{} 缺失（{error}）：先跑 record", recording_path.display())
        }),
    )
    .expect("录制必须能解析");

    match (compute(case), recording) {
        (Outcome::Thrown, Recording { throws: true, .. }) => Ok(()),
        (Outcome::Thrown, Recording { result_text, .. }) => Err(format!(
            "{}\n    Node: {:?}\n    Rust: 抛错",
            case.name, result_text
        )),
        (Outcome::Value(actual), Recording { throws: true, .. }) => Err(format!(
            "{}\n    Node: 抛错\n    Rust: {:?}",
            case.name, actual
        )),
        (Outcome::Value(actual), Recording { result_text, .. }) => {
            if actual == result_text {
                Ok(())
            } else {
                Err(format!(
                    "{}\n    Node: {:?}\n    Rust: {:?}",
                    case.name, result_text, actual
                ))
            }
        }
    }
}

#[test]
fn approval_decisions_match_the_node_recordings() {
    let table: CaseTable = serde_json::from_str(
        &std::fs::read_to_string(fixtures_dir().join("cases.json"))
            .expect("fixtures/approval/cases.json 缺失：先跑 write"),
    )
    .expect("cases.json 必须能解析");

    let failures: Vec<String> = table
        .cases
        .iter()
        .filter_map(|case| run_case(case).err())
        .collect();
    assert!(
        failures.is_empty(),
        "{} / {} 条审批用例与 Node 录制不一致：\n{}",
        failures.len(),
        table.cases.len(),
        failures.join("\n")
    );
}

/// 契约规模闸门：矩阵缩水会让「碰巧全绿」变得容易，重放条数必须钉住下限。
#[test]
fn the_case_matrix_stays_broad() {
    let table: CaseTable = serde_json::from_str(
        &std::fs::read_to_string(fixtures_dir().join("cases.json")).expect("cases.json"),
    )
    .expect("cases.json 必须能解析");
    assert!(
        table.cases.len() >= 80,
        "审批契约用例只剩 {} 条（要求 ≥ 80）",
        table.cases.len()
    );
    for required in [
        "commandPrefix",
        "matchApprovalRule",
        "toRulePath",
        "parseCommandPolicy",
        "matchCommandPolicy",
        "isFileDeletionCommand",
        "assessCommandRisk",
        "combined",
    ] {
        assert!(
            table.cases.iter().any(|case| case.function == required),
            "用例表缺少 {required} 的覆盖"
        );
    }
    for platform in ["win32", "posix"] {
        assert!(
            table
                .cases
                .iter()
                .any(|case| case.platform.as_deref() == Some(platform)),
            "用例表缺少 {platform} 平台分支"
        );
    }
}
