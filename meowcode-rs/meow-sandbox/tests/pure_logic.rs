//! 纯逻辑档契约：Rust 实现与 Node 录制（`meowcode-rs/fixtures/sandbox/cases.json`）逐条比对。
//!
//! - 录制：`node scripts/rust-sandbox-contract.mjs record`（直接 import `dist/agent/sandbox/**`）；
//! - 漂移检查：`node scripts/rust-sandbox-contract.mjs check`；
//! - 本文件比 Rust 与录制：判定、文案、键序、字节都要一样。
//!
//! 机器相关路径在录制里是占位符（`$FIXTURES` / `$DIST` / `$EXECPATH`），
//! 这里用本机算出来的真实路径回填后再比，所以 fixture 不绑定录制机器。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use meow_sandbox::abi;
use meow_sandbox::boundary;
use meow_sandbox::denial::{SandboxDenialInput, classify_sandbox_denial};
use meow_sandbox::errors::{
    SandboxConfigError, SandboxConfigErrorCode, Win32Error, sandbox_error_message,
};
use meow_sandbox::exec::{
    ExecSpec, cleanup_old_sandbox_temp_dirs, default_sandbox_temp_root, runner_env,
    sandbox_node_path, sandbox_runner_path, unavailable, wrap_exec_spec,
};
use meow_sandbox::jsstr::slice_utf16;
use meow_sandbox::policy::{
    INVALID_ENV_LOG_PREFIX, normalize_sandbox_settings, read_sandbox_settings_from_env,
    reset_sandbox_settings_for_tests, set_sandbox_settings,
};
use meow_sandbox::runner_args::{
    RunnerInvocation, build_runner_argv, build_windows_command_line, parse_runner_argv,
    resolve_executable_on_path,
};
use meow_sandbox::sid::{temp_write_sid, workspace_write_sid};
use meow_sandbox::types::{
    SandboxSettings, constants_map as type_constants, default_sandbox_settings,
};
use meow_sandbox::winpath;
use serde_json::{Map, Value};

const FIXTURE_JSON: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../fixtures/sandbox/cases.json"
));

fn fixtures_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("fixtures")
        .join("sandbox")
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..")
}

fn dist_sandbox_dir() -> PathBuf {
    repo_root().join("dist").join("agent").join("sandbox")
}

/// 录制时的占位符 → 本机真实路径。
///
/// 路径必须先规范化：`CARGO_MANIFEST_DIR` 拼出来的 `..` 段会让 `join` 的结果带上
/// 未归一化的片段，而 Node 录制时用的是 `path.resolve` 的规范路径。
fn substitutions(recorded: &Map<String, Value>) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    map.insert(
        "$FIXTURES".to_string(),
        meow_sandbox::sid::canonicalize_existing_path(&fixtures_dir().to_string_lossy())
            .expect("fixtures/sandbox exists"),
    );
    map.insert(
        "$DIST".to_string(),
        meow_sandbox::sid::canonicalize_existing_path(&dist_sandbox_dir().to_string_lossy())
            .expect("dist/agent/sandbox exists"),
    );
    // `$EXECPATH` 是 Node 的 `process.execPath`，Rust 侧没有等价物，直接用录制值。
    if let Some(value) = recorded.get("$EXECPATH").and_then(Value::as_str) {
        map.insert("$EXECPATH".to_string(), value.to_string());
    }
    map
}

fn substitute(value: &Value, map: &BTreeMap<String, String>) -> Value {
    match value {
        Value::String(text) => {
            let mut out = text.clone();
            for (token, real) in map {
                if out.contains(token.as_str()) {
                    out = out.replace(token.as_str(), real);
                }
            }
            Value::String(out)
        }
        Value::Array(items) => {
            Value::Array(items.iter().map(|item| substitute(item, map)).collect())
        }
        Value::Object(object) => {
            let mut out = Map::new();
            for (key, item) in object {
                out.insert(key.clone(), substitute(item, map));
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

fn string_field(input: &Value, key: &str) -> String {
    input
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

fn string_array(input: &Value, key: &str) -> Vec<String> {
    input
        .get(key)
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .map(|item| item.as_str().unwrap_or_default().to_string())
                .collect()
        })
        .unwrap_or_default()
}

/// `null` = 这个 env 键不存在（与 Node `??` 的 nullish 语义一致）。
fn env_map(input: &Value, key: &str) -> Map<String, Value> {
    let mut out = Map::new();
    if let Some(Value::Object(object)) = input.get(key) {
        for (name, value) in object {
            if value.is_null() {
                continue;
            }
            out.insert(name.clone(), value.clone());
        }
    }
    out
}

fn error_code(name: &str) -> SandboxConfigErrorCode {
    match name {
        "not_win32" => SandboxConfigErrorCode::NotWin32,
        "not_ntfs" => SandboxConfigErrorCode::NotNtfs,
        "network_path" => SandboxConfigErrorCode::NetworkPath,
        "no_write_owner" => SandboxConfigErrorCode::NoWriteOwner,
        "temp_inside_workspace" => SandboxConfigErrorCode::TempInsideWorkspace,
        "writable_root_missing" => SandboxConfigErrorCode::WritableRootMissing,
        "grant_timeout" => SandboxConfigErrorCode::GrantTimeout,
        "koffi_missing" => SandboxConfigErrorCode::KoffiMissing,
        "runner_missing" => SandboxConfigErrorCode::RunnerMissing,
        "read_only_unsupported" => SandboxConfigErrorCode::ReadOnlyUnsupported,
        "probe_failed" => SandboxConfigErrorCode::ProbeFailed,
        other => panic!("unknown sandbox config error code: {other}"),
    }
}

fn cwd_string() -> String {
    std::env::current_dir()
        .map(|path| path.to_string_lossy().to_string())
        .unwrap_or_else(|_| ".".to_string())
}

fn no_drive_cwd(_device: &str) -> Option<String> {
    None
}

/// 目录 mtime 必须改**目录本身**（Node 的 `statSync(target).mtimeMs`），
/// Windows 上要 `FILE_FLAG_BACKUP_SEMANTICS` 才拿得到目录句柄。
#[cfg(windows)]
fn set_dir_mtime(path: &Path, when: std::time::SystemTime) {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    /// `SetFileTime` 需要 `FILE_WRITE_ATTRIBUTES`；只读句柄会被拒。
    const FILE_WRITE_ATTRIBUTES: u32 = 0x0100;
    let handle = std::fs::OpenOptions::new()
        .access_mode(FILE_WRITE_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
        .expect("open entry dir");
    handle.set_modified(when).expect("set entry mtime");
}

#[cfg(not(windows))]
fn set_dir_mtime(path: &Path, when: std::time::SystemTime) {
    let handle = std::fs::File::open(path).expect("open entry dir");
    handle.set_modified(when).expect("set entry mtime");
}

/// 逐 kind 求值；返回 `serde_json::Value`（键序与 Node 的 `JSON.stringify` 一致）。
fn evaluate(kind: &str, input: &Value) -> Value {
    match kind {
        "types.constants" => Value::Object(type_constants()),
        "types.defaults" => serde_json::to_value(default_sandbox_settings()).unwrap(),

        "policy.normalize" => {
            let raw = if input
                .get("rawIsUndefined")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                None
            } else {
                input.get("raw")
            };
            let platform = string_field(input, "platform");
            serde_json::to_value(normalize_sandbox_settings(raw, &platform)).unwrap()
        }
        "policy.env" => {
            let mut env = Map::new();
            let payload_is_undefined = input
                .get("payloadIsUndefined")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if !payload_is_undefined {
                env.insert(
                    "MEOWCODE_SANDBOX".to_string(),
                    input.get("payload").cloned().unwrap_or(Value::Null),
                );
            }
            let platform = string_field(input, "platform");
            let outcome = read_sandbox_settings_from_env(&env, &platform);
            let mut out = Map::new();
            out.insert(
                "settings".to_string(),
                serde_json::to_value(&outcome.settings).unwrap(),
            );
            let logged = outcome.log_line.is_some();
            out.insert("logged".to_string(), Value::Bool(logged));
            out.insert(
                "logPrefix".to_string(),
                match &outcome.log_line {
                    None => Value::Null,
                    Some(line) => Value::String(slice_utf16(line, INVALID_ENV_LOG_PREFIX.len())),
                },
            );
            out.insert(
                "logPrefixMatches".to_string(),
                match &outcome.log_line {
                    None => Value::Null,
                    Some(line) => Value::Bool(line.starts_with(INVALID_ENV_LOG_PREFIX)),
                },
            );
            Value::Object(out)
        }
        "policy.singleton" => {
            let platform = string_field(input, "platform");
            reset_sandbox_settings_for_tests();
            let mut results: Vec<Value> = Vec::new();
            for op in input
                .get("ops")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
            {
                match op.get("op").and_then(Value::as_str).unwrap_or_default() {
                    "get" => results
                        .push(serde_json::to_value(meow_sandbox::get_sandbox_settings()).unwrap()),
                    "set" => {
                        let next = op.get("value");
                        results.push(
                            serde_json::to_value(set_sandbox_settings(next, &platform)).unwrap(),
                        );
                    }
                    "reset" => {
                        reset_sandbox_settings_for_tests();
                        results.push(Value::Null);
                    }
                    other => panic!("unknown singleton op: {other}"),
                }
            }
            reset_sandbox_settings_for_tests();
            let mut out = Map::new();
            out.insert("results".to_string(), Value::Array(results));
            Value::Object(out)
        }

        "denial.classify" => {
            let denial_input = SandboxDenialInput {
                exit_code: input.get("exitCode").and_then(Value::as_i64),
                output: string_field(input, "output"),
                command: string_field(input, "command"),
                timed_out: input
                    .get("timedOut")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                aborted: input
                    .get("aborted")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                spawn_error: input
                    .get("spawnError")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                writable_roots: input
                    .get("writableRoots")
                    .and_then(Value::as_array)
                    .map(|items| {
                        items
                            .iter()
                            .map(|item| item.as_str().unwrap_or_default().to_string())
                            .collect()
                    }),
            };
            match classify_sandbox_denial(&denial_input) {
                None => Value::Null,
                Some(denial) => {
                    // 键序与 Node 录制一致：kind / [evidence] / exitCode / writableRoots / evidenceUnits。
                    let mut out = Map::new();
                    out.insert(
                        "kind".to_string(),
                        serde_json::to_value(denial.kind).unwrap(),
                    );
                    // 含孤立代理时两侧一起省略 `evidence`（Rust 的 String 装不下），只比码元。
                    if !meow_sandbox::jsstr::has_lone_surrogate(&denial.evidence_utf16) {
                        out.insert(
                            "evidence".to_string(),
                            Value::String(denial.evidence.clone()),
                        );
                    }
                    out.insert(
                        "exitCode".to_string(),
                        match denial.exit_code {
                            None => Value::Null,
                            Some(code) => Value::from(code),
                        },
                    );
                    out.insert(
                        "writableRoots".to_string(),
                        Value::Array(
                            denial
                                .writable_roots
                                .iter()
                                .map(|root| Value::String(root.clone()))
                                .collect(),
                        ),
                    );
                    out.insert(
                        "evidenceUnits".to_string(),
                        Value::Array(
                            denial
                                .evidence_utf16
                                .iter()
                                .map(|unit| Value::from(*unit as u64))
                                .collect(),
                        ),
                    );
                    Value::Object(out)
                }
            }
        }

        "errors.message" => Value::String(
            sandbox_error_message(error_code(&string_field(input, "code"))).to_string(),
        ),
        "errors.instance" => {
            let code = error_code(&string_field(input, "code"));
            let message = string_field(input, "message");
            let detail_is_undefined = input
                .get("detailIsUndefined")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let instance = if detail_is_undefined {
                SandboxConfigError::new(code, message)
            } else {
                SandboxConfigError::with_detail(
                    code,
                    message,
                    input
                        .get("detail")
                        .and_then(Value::as_str)
                        .unwrap_or_default(),
                )
            };
            let mut out = Map::new();
            out.insert(
                "name".to_string(),
                Value::String(instance.name().to_string()),
            );
            out.insert(
                "message".to_string(),
                Value::String(instance.message.clone()),
            );
            out.insert(
                "code".to_string(),
                Value::String(instance.code.as_str().to_string()),
            );
            out.insert(
                "detail".to_string(),
                match &instance.detail {
                    None => Value::Null,
                    Some(detail) => Value::String(detail.clone()),
                },
            );
            out.insert(
                "hasDetail".to_string(),
                Value::Bool(instance.detail.is_some()),
            );
            out.insert("isError".to_string(), Value::Bool(true));
            Value::Object(out)
        }

        "runnerArgs.build" => {
            let action = string_field(input, "action");
            let invocation = if action == "revoke" {
                RunnerInvocation::Revoke {
                    workspace: string_field(input, "workspace"),
                    writable_roots: string_array(input, "writableRoots"),
                }
            } else {
                let mode = match string_field(input, "mode").as_str() {
                    "workspace-write" => meow_sandbox::SandboxMode::WorkspaceWrite,
                    "read-only" => meow_sandbox::SandboxMode::ReadOnly,
                    other => panic!("unexpected mode in build case: {other}"),
                };
                RunnerInvocation::Run {
                    workspace: string_field(input, "workspace"),
                    writable_roots: string_array(input, "writableRoots"),
                    temp_root: input
                        .get("tempRoot")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                    mode,
                    executable: string_field(input, "executable"),
                    args: string_array(input, "args"),
                }
            };
            serde_json::to_value(build_runner_argv(&invocation)).unwrap()
        }
        "runnerArgs.parse" => {
            let argv = string_array(input, "argv");
            match parse_runner_argv(&argv) {
                Ok(invocation) => serde_json::to_value(invocation).unwrap(),
                Err(error) => {
                    let mut inner = Map::new();
                    inner.insert("name".to_string(), Value::String(error.name().to_string()));
                    inner.insert("message".to_string(), Value::String(error.message.clone()));
                    let mut out = Map::new();
                    out.insert("error".to_string(), Value::Object(inner));
                    Value::Object(out)
                }
            }
        }
        "runnerArgs.quote" => Value::String(build_windows_command_line(
            &string_field(input, "file"),
            &string_array(input, "args"),
        )),
        "runnerArgs.resolve" => {
            let env = env_map(input, "env");
            match resolve_executable_on_path(
                &string_field(input, "file"),
                &env,
                &string_field(input, "platform"),
            ) {
                None => Value::Null,
                Some(resolved) => Value::String(resolved),
            }
        }

        "winpath.isAbsolute" => Value::Bool(winpath::is_absolute(&string_field(input, "value"))),
        "winpath.extname" => Value::String(winpath::extname(&string_field(input, "value"))),
        "winpath.parseRoot" => Value::String(winpath::parse_root(&string_field(input, "value"))),
        "winpath.join" => {
            let parts = string_array(input, "parts");
            Value::String(winpath::join(&parts))
        }
        "winpath.relative" => Value::String(winpath::relative(
            &string_field(input, "from"),
            &string_field(input, "to"),
            &cwd_string(),
            &no_drive_cwd,
        )),

        "sid.workspace" => Value::String(workspace_write_sid(&string_field(input, "value"))),
        "sid.temp" => Value::String(temp_write_sid(&string_field(input, "value"))),

        "boundary.tempRoot" => {
            let cwd = cwd_string();
            let workspace = string_field(input, "workspace");
            let temp_root = string_field(input, "tempRoot");
            if boundary::temp_root_is_inside_workspace(&workspace, &temp_root, &cwd, &no_drive_cwd)
            {
                let mut inner = Map::new();
                inner.insert("name".to_string(), Value::String("Error".to_string()));
                inner.insert(
                    "message".to_string(),
                    Value::String(boundary::temp_root_error_message(&temp_root)),
                );
                let mut out = Map::new();
                out.insert("error".to_string(), Value::Object(inner));
                Value::Object(out)
            } else {
                Value::Null
            }
        }
        "boundary.privateTemp" => {
            let cwd = cwd_string();
            let dirs = string_array(input, "writableDirs");
            let temp_dir = string_field(input, "tempDir");
            match boundary::private_temp_overlap(&dirs, &temp_dir, &cwd, &no_drive_cwd) {
                None => Value::Null,
                Some(dir) => {
                    let mut inner = Map::new();
                    inner.insert("name".to_string(), Value::String("Error".to_string()));
                    inner.insert(
                        "message".to_string(),
                        Value::String(boundary::private_temp_error_message(&temp_dir, &dir)),
                    );
                    let mut out = Map::new();
                    out.insert("error".to_string(), Value::Object(inner));
                    Value::Object(out)
                }
            }
        }

        "abi.constants" => Value::Object(abi::constants_map()),

        "winErrors.format" => {
            let detail_is_undefined = input
                .get("detailIsUndefined")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let detail = if detail_is_undefined {
                None
            } else {
                input
                    .get("detail")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            };
            let error = Win32Error::new(
                string_field(input, "api"),
                input
                    .get("win32Code")
                    .and_then(Value::as_u64)
                    .unwrap_or_default() as u32,
                detail,
            );
            let mut out = Map::new();
            out.insert("name".to_string(), Value::String(error.name().to_string()));
            out.insert("message".to_string(), Value::String(error.message()));
            out.insert("api".to_string(), Value::String(error.api.clone()));
            out.insert("win32Code".to_string(), Value::from(error.win32_code));
            out.insert("isError".to_string(), Value::Bool(true));
            Value::Object(out)
        }

        "client.unavailable" => {
            let code = error_code(&string_field(input, "code"));
            serde_json::to_value(unavailable(code, &string_field(input, "detail"))).unwrap()
        }
        "client.runnerEnv" => {
            let base = env_map(input, "base");
            let process_env = env_map(input, "processEnv");
            Value::Object(runner_env(&base, &process_env))
        }
        "client.tempRoot" => {
            let env = env_map(input, "env");
            Value::String(default_sandbox_temp_root(&env))
        }
        "client.runnerPath" => {
            let env = env_map(input, "env");
            Value::String(sandbox_runner_path(&env, &string_field(input, "moduleDir")))
        }
        "client.nodePath" => {
            let env = env_map(input, "env");
            Value::String(sandbox_node_path(&env, &string_field(input, "execPath")))
        }
        "client.wrapExecSpec" => {
            let spec: ExecSpec =
                serde_json::from_value(input.get("spec").cloned().unwrap_or(Value::Null))
                    .expect("wrapExecSpec case carries a valid ExecSpec");
            let settings: SandboxSettings =
                serde_json::from_value(input.get("settings").cloned().unwrap_or(Value::Null))
                    .expect("wrapExecSpec case carries valid SandboxSettings");
            let env = env_map(input, "env");
            match wrap_exec_spec(
                &spec,
                &settings,
                &env,
                &dist_sandbox_dir().to_string_lossy(),
                &substitutions(&Map::new())
                    .get("$EXECPATH")
                    .cloned()
                    .unwrap_or_default(),
                "win32",
            ) {
                Ok(wrapped) => {
                    let mut out = Map::new();
                    out.insert("spec".to_string(), serde_json::to_value(wrapped).unwrap());
                    Value::Object(out)
                }
                Err(unavailable) => {
                    let mut out = Map::new();
                    out.insert(
                        "unavailable".to_string(),
                        serde_json::to_value(unavailable).unwrap(),
                    );
                    Value::Object(out)
                }
            }
        }
        "client.cleanupTempDirs" => {
            let local_app_data = std::env::temp_dir().join(format!(
                "meow-sandbox-contract-rs-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0)
            ));
            let root = local_app_data.join("MeowCode").join("sandbox-temp");
            std::fs::create_dir_all(&root).expect("create sandbox temp root");
            let now_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0);
            for entry in input
                .get("entries")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
            {
                let name = entry
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let age_ms = entry.get("ageMs").and_then(Value::as_i64).unwrap_or(0);
                let target = root.join(&name);
                std::fs::create_dir_all(&target).expect("create entry dir");
                let when = std::time::UNIX_EPOCH
                    + std::time::Duration::from_millis((now_ms - age_ms) as u64);
                set_dir_mtime(&target, when);
            }
            let removed = cleanup_old_sandbox_temp_dirs(&root.to_string_lossy(), now_ms);
            let mut remaining: Vec<String> = std::fs::read_dir(&root)
                .expect("read sandbox temp root")
                .flatten()
                .map(|entry| entry.file_name().to_string_lossy().to_string())
                .collect();
            remaining.sort();
            let _ = std::fs::remove_dir_all(&local_app_data);
            let mut out = Map::new();
            out.insert("removed".to_string(), Value::from(removed as u64));
            out.insert(
                "remainingNames".to_string(),
                Value::Array(remaining.into_iter().map(Value::String).collect()),
            );
            Value::Object(out)
        }

        other => panic!("unknown case kind: {other}"),
    }
}

#[test]
fn every_recorded_case_matches_the_node_evaluation() {
    let fixture: Value = serde_json::from_str(FIXTURE_JSON).expect("fixture parses as JSON");
    let recorded_placeholders = fixture
        .get("placeholders")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let map = substitutions(&recorded_placeholders);

    let cases = fixture
        .get("cases")
        .and_then(Value::as_array)
        .expect("fixture carries a cases array");
    assert!(
        cases.len() >= 60,
        "覆盖矩阵被削过：只有 {} 条，契约要求 >= 60",
        cases.len()
    );

    let mut failures: Vec<String> = Vec::new();
    for case in cases {
        let id = case
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("<no id>")
            .to_string();
        let kind = case
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("<no kind>")
            .to_string();
        let input = substitute(case.get("input").unwrap_or(&Value::Null), &map);
        let expected = substitute(case.get("expected").unwrap_or(&Value::Null), &map);

        let actual = evaluate(&kind, &input);
        let expected_text = serde_json::to_string(&expected).unwrap();
        let actual_text = serde_json::to_string(&actual).unwrap();
        if expected_text != actual_text {
            failures.push(format!(
                "{id} ({kind})\n  expected: {expected_text}\n  actual:   {actual_text}"
            ));
        }
    }

    if !failures.is_empty() {
        let shown: Vec<&String> = failures.iter().take(25).collect();
        panic!(
            "{} / {} 条契约用例与 Node 录制不一致（前 25 条）：\n{}",
            failures.len(),
            cases.len(),
            shown
                .iter()
                .map(|item| item.as_str())
                .collect::<Vec<_>>()
                .join("\n")
        );
    }
}

#[test]
fn the_matrix_covers_every_documented_dimension() {
    let fixture: Value = serde_json::from_str(FIXTURE_JSON).expect("fixture parses as JSON");
    let cases = fixture
        .get("cases")
        .and_then(Value::as_array)
        .expect("fixture carries a cases array");
    let kinds: std::collections::BTreeSet<&str> = cases
        .iter()
        .filter_map(|case| case.get("kind").and_then(Value::as_str))
        .collect();
    for required in [
        "types.constants",
        "types.defaults",
        "policy.normalize",
        "policy.env",
        "policy.singleton",
        "denial.classify",
        "errors.message",
        "errors.instance",
        "runnerArgs.build",
        "runnerArgs.parse",
        "runnerArgs.quote",
        "runnerArgs.resolve",
        "winpath.isAbsolute",
        "winpath.extname",
        "winpath.join",
        "winpath.relative",
        "winpath.parseRoot",
        "sid.workspace",
        "sid.temp",
        "boundary.tempRoot",
        "boundary.privateTemp",
        "abi.constants",
        "winErrors.format",
        "client.unavailable",
        "client.runnerEnv",
        "client.tempRoot",
        "client.runnerPath",
        "client.nodePath",
        "client.wrapExecSpec",
        "client.cleanupTempDirs",
    ] {
        assert!(kinds.contains(required), "覆盖矩阵缺少维度：{required}");
    }
}

#[test]
fn recording_metadata_matches() {
    let fixture: Value = serde_json::from_str(FIXTURE_JSON).expect("fixture parses as JSON");
    assert_eq!(
        fixture.get("platform").and_then(Value::as_str),
        Some("win32"),
        "沙箱契约必须在 Windows 上录制（path.win32 语义 + win32 才能启用）"
    );
    assert_eq!(
        fixture.get("count").and_then(Value::as_u64),
        fixture
            .get("cases")
            .and_then(Value::as_array)
            .map(|cases| cases.len() as u64)
    );
}

#[test]
fn sha256_matches_the_published_vectors() {
    // SID 派生依赖 SHA-256；这里用公开向量把实现钉死。
    let digest = meow_sandbox::sha256::digest(b"abc");
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    assert_eq!(
        hex,
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    let empty = meow_sandbox::sha256::digest(b"");
    let empty_hex: String = empty.iter().map(|byte| format!("{byte:02x}")).collect();
    assert_eq!(
        empty_hex,
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
}
