//! `src/agent/prompt-segments.ts` 与 `src/agent/exec/posix-shell.ts` 的契约：
//! `meowcode-rs/fixtures/prompt/expected.json`（`node scripts/rust-prompt-contract.mjs record`）。
//!
//! 比的是最终字符串：这两段字节会进主 Agent 的每次请求，platform / shell / approval / today
//! 任何一个字不同都会让缓存前缀失效。

use std::path::{Path, PathBuf};

use meow_prompt::{
    BEHAVIOR_SEGMENT, EnvironmentFacts, ShellEnv, build_agent_segments, build_environment_segment,
    default_shell_label, is_posix_shell_path, resolve_posix_shell,
};
use serde::Deserialize;
use serde_json::Value;

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../fixtures/prompt");

#[derive(Deserialize)]
struct Table {
    #[serde(rename = "hostPlatform")]
    host_platform: String,
    cases: Vec<Case>,
}

#[derive(Deserialize)]
struct Case {
    op: String,
    #[serde(default)]
    #[serde(rename = "shellPath")]
    shell_path: Option<String>,
    #[serde(default)]
    platform: Option<String>,
    #[serde(default)]
    #[serde(rename = "hostPlatform")]
    host_platform: Option<String>,
    #[serde(default)]
    env: Option<Value>,
    #[serde(default)]
    executables: Option<Vec<String>>,
    #[serde(default)]
    facts: Option<Value>,
    result: Value,
}

fn shell_env(value: Option<&Value>) -> ShellEnv {
    let mut env = ShellEnv::default();
    if let Some(Value::Object(map)) = value {
        env.meowcode_shell = map
            .get("MEOWCODE_SHELL")
            .and_then(Value::as_str)
            .map(str::to_owned);
        env.shell = map.get("SHELL").and_then(Value::as_str).map(str::to_owned);
    }
    env
}

fn facts_of(value: &Value) -> EnvironmentFacts {
    let text = |key: &str| value.get(key).and_then(Value::as_str).map(str::to_owned);
    EnvironmentFacts {
        workspace: text("workspace").unwrap_or_default(),
        platform: text("platform"),
        approval_mode: text("approvalMode"),
        today: text("today"),
        shell: text("shell"),
    }
}

#[test]
fn prompt_segments_and_shell_labels_match_node() {
    let path = PathBuf::from(Path::new(FIXTURES)).join("expected.json");
    let table: Table = serde_json::from_str(
        &std::fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("{} 缺失（{error}）：先跑 record", path.display())),
    )
    .expect("expected.json 必须能解析");

    let mut mismatches = Vec::new();
    for (index, case) in table.cases.iter().enumerate() {
        let env = shell_env(case.env.as_ref());
        let executables = case.executables.clone().unwrap_or_default();
        let is_executable = |candidate: &str| executables.iter().any(|item| item == candidate);
        let host = case
            .host_platform
            .clone()
            .unwrap_or_else(|| table.host_platform.clone());

        let actual: Value = match case.op.as_str() {
            "isPosixShellPath" => Value::Bool(is_posix_shell_path(
                case.shell_path.as_deref().unwrap_or(""),
            )),
            "resolvePosixShell" => Value::String(resolve_posix_shell(&env, &is_executable)),
            "defaultShellLabel" => Value::String(default_shell_label(
                case.platform.as_deref().unwrap_or(""),
                &host,
                &env,
                &is_executable,
            )),
            "buildEnvironmentSegment" => {
                let facts = facts_of(case.facts.as_ref().expect("facts 必须在用例里"));
                Value::String(build_environment_segment(
                    &facts,
                    &host,
                    &env,
                    &is_executable,
                ))
            }
            "buildAgentSegments" => {
                let facts = facts_of(case.facts.as_ref().expect("facts 必须在用例里"));
                Value::Array(
                    build_agent_segments(&facts, &host, &env, &is_executable)
                        .into_iter()
                        .map(Value::String)
                        .collect(),
                )
            }
            "behaviorSegment" => Value::String(BEHAVIOR_SEGMENT.to_owned()),
            other => panic!("未知 op：{other}"),
        };

        if actual != case.result {
            mismatches.push(format!(
                "#{index} {}\n    Node: {}\n    Rust: {actual}",
                case.op, case.result
            ));
        }
    }

    assert!(
        mismatches.is_empty(),
        "{} / {} 条 prompt 用例与 Node 不一致（前 5 条）：\n{}",
        mismatches.len(),
        table.cases.len(),
        mismatches
            .iter()
            .take(5)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    );
}
