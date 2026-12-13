//! 执行类工具契约（run_command / run_code / job）。
//!
//! Node 侧（唯一事实来源）：`node scripts/rust-tool-exec-contract.mjs record`
//! → `meowcode-rs/fixtures/tool-exec/*.json`。
//!
//! 这里逐条重放并**逐字节比对**：工具回执（键序与 Node 一致）+ 请求之后的文件树。
//! 归一化只覆盖非确定性字段（时间戳、随机后缀、耗时、job id、临时目录名、
//! 工作区与工作区外落点的绝对路径），规则与录制器一一对应。

use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use meow_tool_exec::code_mode::{
    CodeModeInput, HostToolBridge, HostToolResult, run_code_in_sandbox,
};
use meow_tool_exec::jobs::{JobManager, LocalJobManager};
use meow_tool_exec::run_command::{RunCommandOptions, ToolResult, run_command};
use meow_tool_exec::shell::SandboxOverride;
use serde_json::{Map, Value, json};

/// 沙箱执行、后台任务与真实子进程都要串行：并行时 Windows 会很快回收 PID，
/// 「进程树不留残留」之类的判定就会误报。
static TEST_LOCK: Mutex<()> = Mutex::new(());

fn serial() -> MutexGuard<'static, ()> {
    TEST_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// `meowcode-rs/`（workspace 根）
fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..")
}

fn fixture_dir() -> PathBuf {
    repo_root().join("fixtures").join("tool-exec")
}

struct Fixture {
    meta: Map<String, Value>,
    cases: Vec<Value>,
}

fn load(group: &str) -> Fixture {
    let path = fixture_dir().join(format!("{group}.json"));
    let text = std::fs::read_to_string(&path).unwrap_or_else(|error| {
        panic!("读不到 {path:?}：{error}（先跑 node scripts/rust-tool-exec-contract.mjs record）")
    });
    let parsed: Value = serde_json::from_str(&text).expect("fixture 是合法 JSON");
    let meta = parsed.as_object().cloned().unwrap_or_default();
    let cases = parsed
        .get("cases")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    Fixture { meta, cases }
}

/// 录像里的 rg 绝对路径属于录制机（`D:\MeowCode\node_modules\...`）。
///
/// CI 的 checkout 在别的盘/别的目录，那个路径必然不存在；直接拿来 spawn 会让
/// 所有搜索用例整组失败。这里按仓库里的 pnpm 布局找回同一个包（版本由 lockfile 钉死），
/// 再退回 PATH —— 契约要的是同一个二进制，不是同一个绝对路径。
fn resolve_ripgrep(recorded: &str) -> String {
    if Path::new(recorded).is_file() {
        return recorded.to_string();
    }
    // `repo_root()` 末尾带 `..`，不能再对它取 parent；这里从 crate 目录往上两级。
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let workspace_root = manifest
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .unwrap_or_else(|| manifest.to_path_buf());
    let package = Path::new("node_modules")
        .join("@vscode")
        .join("ripgrep-win32-x64")
        .join("bin")
        .join("rg.exe");
    let mut candidates = vec![workspace_root.join(&package)];
    let pnpm = workspace_root.join("node_modules").join(".pnpm");
    if let Ok(entries) = std::fs::read_dir(&pnpm) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with("@vscode+ripgrep-win32-x64@") {
                candidates.push(entry.path().join("node_modules").join(&package));
            }
        }
    }
    if let Some(found) = candidates.into_iter().find(|path| path.is_file()) {
        return found.to_string_lossy().into_owned();
    }
    let binary = if cfg!(windows) { "rg.exe" } else { "rg" };
    if let Ok(path) = std::env::var("PATH") {
        for directory in std::env::split_paths(&path) {
            let candidate = directory.join(binary);
            if candidate.is_file() {
                return candidate.to_string_lossy().into_owned();
            }
        }
    }
    recorded.to_string()
}

// ---------------------------------------------------------------------------
// 归一化（与录制器的 `normalizeText` / `normalizeToolOutputNames` 一一对应）
// ---------------------------------------------------------------------------

fn normalize_tool_output_names(text: &str) -> String {
    let re = regex::Regex::new(
        r"(\.meowcode[\\/]tool-output[\\/][A-Za-z0-9_]+)-\d{4}-\d{2}-\d{2}T\d{2}-\d{2}-\d{2}-\d{3}Z-[0-9a-f]{8}\.log",
    )
    .expect("静态模式");
    re.replace_all(text, "$1-<STAMP>-<RAND>.log").into_owned()
}

/// Node 报错栈里的版本号和内部行号属于运行时，不是契约。
///
/// 录像是在 `v24.21.0` 上录的；CI 的 setup-node 会随 24.x 补丁升级，开发机的 PATH
/// 里甚至可能是 v22 —— 同一个错误，`node:fs:2482` 会变成 `node:fs:2430`。
/// 归一化掉这些漂移，剩下的错误码、errno、syscall 和路径仍然逐字节比。
fn normalize_node_runtime(text: &str) -> String {
    let version = regex::Regex::new(r"Node\.js v\d+\.\d+\.\d+").expect("静态模式");
    let out = version.replace_all(text, "Node.js v<VERSION>").into_owned();
    let frame = regex::Regex::new(r"\bnode:([A-Za-z0-9_./]+):(\d+):(\d+)").expect("静态模式");
    let out = frame.replace_all(&out, "node:$1:<LINE>:<COL>").into_owned();
    // 代码框首行只有 `node:fs:2482`，没有列号
    let bare = regex::Regex::new(r"\bnode:([A-Za-z0-9_./]+):(\d+)\b").expect("静态模式");
    bare.replace_all(&out, "node:$1:<LINE>").into_owned()
}

struct Normalizer {
    workspace: String,
    outside_path: String,
    outside_dir: String,
}

impl Normalizer {
    fn new(meta: &Map<String, Value>, workspace: &Path) -> Self {
        Self {
            workspace: workspace.to_string_lossy().to_string(),
            outside_path: meta
                .get("outsidePath")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            outside_dir: meta
                .get("outsideDir")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        }
    }

    fn text(&self, input: &str) -> String {
        let mut out = normalize_node_runtime(input);
        if !self.workspace.is_empty() {
            out = out.replace(&self.workspace, "<WS>");
            out = out.replace(&self.workspace.replace('\\', "\\\\"), "<WS>");
        }
        out = normalize_tool_output_names(&out);
        out = regex::Regex::new(r"\bjob-[0-9a-z]+-[0-9a-f]{6}\b")
            .expect("静态模式")
            .replace_all(&out, "job-<ID>")
            .into_owned();
        out = regex::Regex::new(r" in \d+\.\ds")
            .expect("静态模式")
            .replace_all(&out, " in <SECS>s")
            .into_owned();
        out = regex::Regex::new(r"still running after \d+s")
            .expect("静态模式")
            .replace_all(&out, "still running after <SECS>s")
            .into_owned();
        out = regex::Regex::new(r"\bmb-[A-Za-z0-9]{6}\b")
            .expect("静态模式")
            .replace_all(&out, "mb-<TMP>")
            .into_owned();
        if !self.outside_path.is_empty() {
            out = out.replace(&self.outside_path, "<OUTSIDE>");
        }
        if !self.outside_dir.is_empty() {
            out = out.replace(&self.outside_dir, "<OUTSIDE_DIR>");
        }
        out
    }

    fn value(&self, value: &Value) -> Value {
        match value {
            Value::String(text) => Value::String(self.text(text)),
            Value::Array(items) => {
                Value::Array(items.iter().map(|item| self.value(item)).collect())
            }
            Value::Object(map) => {
                let mut out = Map::new();
                for (key, item) in map {
                    out.insert(key.clone(), self.value(item));
                }
                Value::Object(out)
            }
            other => other.clone(),
        }
    }
}

/// 把录制时的 `<OUTSIDE>` / `<OUTSIDE_DIR>` 占位符换回真实路径。
fn substitute(value: &Value, meta: &Map<String, Value>) -> Value {
    let outside = meta
        .get("outsidePath")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let outside_dir = meta
        .get("outsideDir")
        .and_then(Value::as_str)
        .unwrap_or_default();
    match value {
        Value::String(text) => Value::String(
            text.replace("<OUTSIDE_DIR>", outside_dir)
                .replace("<OUTSIDE>", outside),
        ),
        Value::Array(items) => {
            Value::Array(items.iter().map(|item| substitute(item, meta)).collect())
        }
        Value::Object(map) => {
            let mut out = Map::new();
            for (key, item) in map {
                out.insert(key.clone(), substitute(item, meta));
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

// ---------------------------------------------------------------------------
// 工作区
// ---------------------------------------------------------------------------

fn make_workspace(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "meow-rs-exec-{tag}-{}-{:08x}",
        std::process::id(),
        random_suffix()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("建临时工作区");
    plain_path(std::fs::canonicalize(&dir).unwrap_or(dir))
}

/// `std::fs::canonicalize` 在 Windows 上会给出 `\\?\C:\...` 扩展路径。
///
/// 沙箱的 `assertLocalNtfs` 会把 `\\` 开头当成 UNC 直接拒绝，Node 的 `fs.realpath`
/// 也不带这个前缀 —— 契约里两边必须是同一种写法。
fn plain_path(path: PathBuf) -> PathBuf {
    let text = path.to_string_lossy().to_string();
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    if let Some(rest) = text.strip_prefix(r"\\?\") {
        return PathBuf::from(rest.to_string());
    }
    path
}

fn random_suffix() -> u32 {
    use std::sync::atomic::{AtomicU32, Ordering};
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.subsec_nanos())
        .unwrap_or(0);
    nanos
        ^ COUNTER
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_mul(0x9e37_79b9)
}

fn apply_setup(workspace: &Path, setup: &Value) {
    let Some(items) = setup.as_array() else {
        return;
    };
    for entry in items {
        let Some(path) = entry.get("path").and_then(Value::as_str) else {
            continue;
        };
        let target = workspace.join(path);
        if let Some(parent) = target.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Some(binary) = entry.get("binary").and_then(Value::as_array) {
            let bytes: Vec<u8> = binary
                .iter()
                .filter_map(|value| value.as_u64().map(|number| number as u8))
                .collect();
            std::fs::write(&target, bytes).expect("写 setup 二进制");
        } else {
            let content = entry.get("content").and_then(Value::as_str).unwrap_or("");
            std::fs::write(&target, content).expect("写 setup 文本");
        }
    }
}

/// 沙箱用例的外部落点：文件存在、目录不存在（`mkdir` 才会真的去创建并撞上沙箱）。
fn prepare_outside(meta: &Map<String, Value>) {
    if let Some(path) = meta.get("outsidePath").and_then(Value::as_str) {
        // 录像里的路径属于录制机。CI 上没有这个父目录，写失败会让沙箱用例
        // 从「EPERM 被拦」退化成「ENOENT 文件不存在」，先补目录。
        if let Some(parent) = Path::new(path).parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(path, "outside\n");
    }
    if let Some(path) = meta.get("outsideDir").and_then(Value::as_str) {
        let _ = std::fs::remove_dir_all(path);
    }
}

fn snapshot_tree(workspace: &Path, sort_log: bool) -> Vec<Value> {
    let mut entries = Vec::new();
    walk(workspace, "", &mut entries, sort_log);
    entries
}

fn walk(dir: &Path, relative: &str, entries: &mut Vec<Value>, sort_log: bool) {
    let Ok(read) = std::fs::read_dir(dir) else {
        return;
    };
    let mut items: Vec<(String, PathBuf, bool)> = read
        .flatten()
        .map(|entry| {
            let name = entry.file_name().to_string_lossy().to_string();
            let is_dir = entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false);
            (name, entry.path(), is_dir)
        })
        .collect();
    items.sort_by(|left, right| left.0.cmp(&right.0));
    for (name, path, is_dir) in items {
        let rel = if relative.is_empty() {
            name.clone()
        } else {
            format!("{relative}/{name}")
        };
        let normalized = normalize_tool_output_names(&rel);
        if is_dir {
            entries.push(json!({ "path": normalized, "kind": "dir" }));
            walk(&path, &rel, entries, sort_log);
            continue;
        }
        let data = std::fs::read(&path).unwrap_or_default();
        let is_text = !data.contains(&0);
        let mut content = if is_text {
            String::from_utf8_lossy(&data).into_owned()
        } else {
            "<BINARY>".to_string()
        };
        if sort_log && rel.contains("tool-output") {
            let mut lines: Vec<&str> = content.split('\n').collect();
            lines.sort_unstable();
            content = lines.join("\n");
        }
        entries.push(json!({ "path": normalized, "kind": "file", "content": content }));
    }
}

// ---------------------------------------------------------------------------
// 工具调用
// ---------------------------------------------------------------------------

/// Node 的 `ToolResult` 键序：run_command 是 `output → ok → spilled → sandboxDenial`，
/// job / run_code 是 `ok → output`。
fn run_command_json(result: &ToolResult) -> Value {
    result.to_json()
}

fn ok_output_json(result: &ToolResult) -> Value {
    let mut map = Map::new();
    map.insert("ok".to_string(), Value::from(result.ok));
    map.insert("output".to_string(), Value::from(result.output.clone()));
    Value::Object(map)
}

fn fake_bridge(marker: &str) -> Option<HostToolBridge> {
    let behaviour = marker
        .strip_prefix("<fake:")
        .and_then(|rest| rest.strip_suffix('>'))?
        .to_string();
    Some(std::sync::Arc::new(
        move |tool: &str, args: Map<String, Value>| match behaviour.as_str() {
            "throw" => Err(format!("bridge refused {tool}")),
            "fail" => Ok(HostToolResult {
                ok: false,
                output: format!("denied {tool}"),
            }),
            _ => Ok(HostToolResult {
                ok: true,
                output: format!(
                    "fake:{tool}:{}",
                    serde_json::to_string(&args).unwrap_or_default()
                ),
            }),
        },
    ))
}

fn dispatch_tool(
    tool: &str,
    input: &Map<String, Value>,
    workspace: &Path,
    options: &Map<String, Value>,
    jobs: Option<&std::sync::Arc<LocalJobManager>>,
) -> Value {
    match tool {
        "run_command" => {
            let command = input.get("command").and_then(Value::as_str).unwrap_or("");
            let background = input.get("background").and_then(Value::as_bool) == Some(true);
            if background {
                return match jobs {
                    Some(manager) => {
                        ok_output_json(&meow_tool_exec::job_tools::start_background_command(
                            manager.as_ref(),
                            command,
                            &workspace.to_string_lossy(),
                        ))
                    }
                    None => json!({
                        "output": "Background jobs are not available in this environment.",
                        "ok": false
                    }),
                };
            }
            let sandbox = match options.get("sandbox").and_then(Value::as_str) {
                Some("bypass") => Some(SandboxOverride::Bypass),
                Some("enforce") => Some(SandboxOverride::Enforce),
                _ => None,
            };
            let jobs_arc: Option<std::sync::Arc<dyn JobManager>> =
                jobs.map(|manager| manager.clone() as std::sync::Arc<dyn JobManager>);
            let result = run_command(
                workspace,
                command,
                RunCommandOptions {
                    timeout_ms: input.get("timeout_ms"),
                    sandbox,
                    aborted: None,
                    jobs: jobs_arc,
                },
            );
            run_command_json(&result)
        }
        "run_code" => {
            let code = input.get("code").and_then(Value::as_str).unwrap_or("");
            let bridge = options
                .get("hostToolBridge")
                .and_then(Value::as_str)
                .and_then(fake_bridge);
            let result = run_code_in_sandbox(CodeModeInput {
                workspace: workspace.to_path_buf(),
                code: code.to_string(),
                allow_outside_workspace: false,
                aborted: None,
                host_tool_bridge: bridge,
                timeout_ms: None,
            });
            let mut map = Map::new();
            map.insert("ok".to_string(), Value::from(result.ok));
            map.insert("output".to_string(), Value::from(result.output));
            Value::Object(map)
        }
        "job" => match jobs {
            Some(manager) => ok_output_json(&meow_tool_exec::job_tools::execute_job_tool(
                manager.as_ref(),
                input,
            )),
            None => json!({
                "output": "Background jobs are not available in this environment.",
                "ok": false
            }),
        },
        other => panic!("未知的工具：{other}"),
    }
}

// ---------------------------------------------------------------------------
// 纯逻辑
// ---------------------------------------------------------------------------

fn json_bool(value: bool) -> Value {
    Value::Bool(value)
}

/// JS 的 `JSON.stringify`：整数值的 number 不带 `.0`。
fn js_number(value: f64) -> Value {
    if value.is_finite() && value.fract() == 0.0 && value.abs() < 9_007_199_254_740_992.0 {
        Value::from(value as i64)
    } else {
        meow_context::js::number_value(value)
    }
}

fn env_map(value: &Value) -> Map<String, Value> {
    value.as_object().cloned().unwrap_or_default()
}

fn run_pure(case: &Value) -> Value {
    let call = case.get("call").and_then(Value::as_str).unwrap_or("");
    let args = case
        .get("args")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let arg = |index: usize| args.get(index).cloned().unwrap_or(Value::Null);
    match call {
        "truncateMiddle" => {
            let text = arg(0).as_str().unwrap_or("").to_string();
            let budget = args
                .get(1)
                .and_then(Value::as_f64)
                .unwrap_or(meow_tool_exec::run_command::MAX_COMMAND_TOKENS);
            let result = meow_tool_exec::run_command::truncate_middle(&text, budget);
            json!({
                "output": result.output,
                "truncated": result.truncated,
                "omitted": js_number(result.omitted),
                "lines": result.lines
            })
        }
        "truncateOutput" => {
            let owned = arg(0);
            let text = owned.as_str().unwrap_or("");
            let truncated =
                meow_context::tool_budget::truncate_to_tokens(text, 3_000.0, None, None);
            json!({ "output": truncated.text, "truncated": truncated.truncated })
        }
        "decodeCommandOutput" => {
            let bytes: Vec<u8> = arg(0)
                .as_array()
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|value| value.as_u64().map(|number| number as u8))
                        .collect()
                })
                .unwrap_or_default();
            let label = arg(1).as_str().map(str::to_string);
            Value::String(meow_tool_exec::decode_command_output(
                &bytes,
                label.as_deref(),
            ))
        }
        "commandEnv" => Value::Object(meow_tool_exec::command_env(&env_map(&arg(0)))),
        "withPythonUtf8Env" => {
            let mut env = env_map(&arg(0));
            meow_tool_exec::env::with_python_utf8_env(&mut env);
            Value::Object(env)
        }
        "withPlainOutputEnv" => {
            let mut env = env_map(&arg(0));
            meow_tool_exec::env::with_plain_output_env(&mut env);
            Value::Object(env)
        }
        "shellMisuseHint" => {
            let owned_output = arg(0);
            let owned_platform = arg(1);
            let output = owned_output.as_str().unwrap_or("");
            let platform = owned_platform.as_str().unwrap_or("win32");
            match meow_tool_exec::shell_misuse_hint(output, platform) {
                Some(hint) => Value::String(hint.to_string()),
                None => Value::Null,
            }
        }
        "commandTimeoutHint" => Value::String(
            meow_tool_exec::command_timeout_hint(arg(0).as_str().unwrap_or("win32")).to_string(),
        ),
        "runCommandToolDescription" => Value::String(meow_tool_exec::run_command_tool_description(
            arg(0).as_str().unwrap_or("win32"),
            &meow_tool_exec::env::process_env(),
        )),
        "powerShellArgv" => Value::Array(
            meow_tool_exec::power_shell_argv(arg(0).as_str().unwrap_or(""))
                .into_iter()
                .map(Value::String)
                .collect(),
        ),
        "posixShellArgv" => Value::Array(
            meow_tool_exec::posix_shell_argv(arg(0).as_str().unwrap_or(""))
                .into_iter()
                .map(Value::String)
                .collect(),
        ),
        "UTF8_OUTPUT_PREAMBLE" => Value::String(meow_tool_exec::UTF8_OUTPUT_PREAMBLE.to_string()),
        "EXIT_CODE_SUFFIX" => Value::String(meow_tool_exec::EXIT_CODE_SUFFIX.to_string()),
        "isPosixShellPath" => json_bool(meow_tool_exec::is_posix_shell_path(
            arg(0).as_str().unwrap_or(""),
        )),
        "defaultShellLabel" => Value::String(meow_tool_exec::default_shell_label(
            arg(0).as_str().unwrap_or("win32"),
            &meow_tool_exec::env::process_env(),
        )),
        "createOutputSink" => {
            let limit = arg(0).as_u64().unwrap_or(0) as usize;
            let mut sink = meow_tool_exec::encoding::CleanSink::new(limit);
            if let Some(chunks) = arg(1).as_array() {
                for chunk in chunks {
                    let bytes: Vec<u8> = chunk
                        .as_array()
                        .map(|items| {
                            items
                                .iter()
                                .filter_map(|value| value.as_u64().map(|number| number as u8))
                                .collect()
                        })
                        .unwrap_or_default();
                    sink.push(&bytes);
                }
            }
            sink.flush();
            json!({
                "buffer": sink.buffer(),
                "tail": sink.tail(),
                "omittedBytes": sink.omitted_bytes(),
                "capped": sink.capped()
            })
        }
        "jobToolDefinition" => meow_tool_exec::job_tool_definition(),
        "isJobTool" => json_bool(meow_tool_exec::is_job_tool(arg(0).as_str().unwrap_or(""))),
        other => panic!("未知的纯逻辑调用：{other}"),
    }
}

// ---------------------------------------------------------------------------
// 用例重放
// ---------------------------------------------------------------------------

fn compare(label: &str, actual: &Value, expected: &Value, failures: &mut Vec<String>) {
    if actual == expected {
        return;
    }
    let actual_text = serde_json::to_string(actual).unwrap_or_default();
    let expected_text = serde_json::to_string(expected).unwrap_or_default();
    let position = actual_text
        .bytes()
        .zip(expected_text.bytes())
        .position(|(left, right)| left != right)
        .unwrap_or_else(|| actual_text.len().min(expected_text.len()));
    // 差异位置可能落在多字节字符中间：往前退到字符边界再切片
    let start = floor_char_boundary(&expected_text, position.saturating_sub(60)).min(
        floor_char_boundary(&actual_text, position.saturating_sub(60)),
    );
    failures.push(format!(
        "{label}\n  首个差异字节 {position}\n  期望: …{}\n  实际: …{}",
        &expected_text[start..],
        &actual_text[start..]
    ));
}

fn floor_char_boundary(text: &str, mut index: usize) -> usize {
    index = index.min(text.len());
    while index > 0 && !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

fn run_tool_case(fixture: &Fixture, case: &Value, failures: &mut Vec<String>) {
    let id = case.get("id").and_then(Value::as_str).unwrap_or("?");
    let workspace = make_workspace(id);
    meow_sandbox::policy::reset_sandbox_settings_for_tests();
    meow_tool_exec::read_state::reset_for_tests();
    apply_setup(&workspace, case.get("setup").unwrap_or(&Value::Null));
    prepare_outside(&fixture.meta);
    if let Some(settings) = case.get("sandbox").and_then(Value::as_object) {
        meow_sandbox::policy::set_sandbox_settings(Some(&Value::Object(settings.clone())), "win32");
    }
    let normalizer = Normalizer::new(&fixture.meta, &workspace);
    let tool = case.get("tool").and_then(Value::as_str).unwrap_or("");
    let input = substitute(case.get("input").unwrap_or(&Value::Null), &fixture.meta);
    let input_map = input.as_object().cloned().unwrap_or_default();
    let options = case
        .get("options")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let sort_log = case.get("sortLog").and_then(Value::as_bool) == Some(true);
    let manager = options
        .get("jobs")
        .and_then(Value::as_str)
        .map(|_| std::sync::Arc::new(LocalJobManager::new()));

    let actual = dispatch_tool(tool, &input_map, &workspace, &options, manager.as_ref());
    let expected = case.get("result").cloned().unwrap_or(Value::Null);
    compare(
        &format!("{id} · ToolResult"),
        &normalizer.value(&actual),
        &normalizer.value(&expected),
        failures,
    );

    let tree = snapshot_tree(&workspace, sort_log);
    let expected_tree = case.get("tree").cloned().unwrap_or(Value::Null);
    compare(
        &format!("{id} · 文件树"),
        &Value::Array(tree),
        &expected_tree,
        failures,
    );

    if let Some(manager) = manager.as_ref() {
        for job in manager.list() {
            let _ = manager.kill(&job.id);
        }
    }
    let _ = std::fs::remove_dir_all(&workspace);
}

fn run_sequence_case(fixture: &Fixture, case: &Value, failures: &mut Vec<String>) {
    let id = case.get("id").and_then(Value::as_str).unwrap_or("?");
    let workspace = make_workspace(id);
    meow_sandbox::policy::reset_sandbox_settings_for_tests();
    apply_setup(&workspace, case.get("setup").unwrap_or(&Value::Null));
    prepare_outside(&fixture.meta);
    let normalizer = Normalizer::new(&fixture.meta, &workspace);
    let manager = std::sync::Arc::new(LocalJobManager::new());

    let steps = case
        .get("steps")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut created: Vec<String> = Vec::new();
    let mut results: Vec<Value> = Vec::new();
    for step in &steps {
        let tool = step.get("tool").and_then(Value::as_str).unwrap_or("");
        let raw_input = substitute(step.get("input").unwrap_or(&Value::Null), &fixture.meta);
        let mut input = raw_input.as_object().cloned().unwrap_or_default();
        if let Some(job_id) = input.get("job_id").and_then(Value::as_str) {
            if let Some(index) = job_id
                .strip_prefix("job-<")
                .and_then(|rest| rest.strip_suffix('>'))
                .and_then(|digits| digits.parse::<usize>().ok())
            {
                let real = created
                    .get(index)
                    .cloned()
                    .unwrap_or_else(|| "job-missing".to_string());
                input.insert("job_id".to_string(), Value::String(real));
            }
        }
        let options = Map::new();
        let result = dispatch_tool(tool, &input, &workspace, &options, Some(&manager));
        results.push(result);
        if tool == "run_command"
            && step
                .get("input")
                .and_then(|value| value.get("background"))
                .and_then(Value::as_bool)
                == Some(true)
        {
            for job in manager.list() {
                if !created.contains(&job.id) {
                    created.push(job.id);
                }
            }
        }
    }

    // 先归一化（`job-<ID>`），再把真实 id 换回 `job-<N>` 占位符 —— 顺序与录制器一致
    let normalized = normalizer.value(&Value::Array(results));
    let remapped: Vec<Value> = normalized
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .map(|value| {
            let mut text = serde_json::to_string(value).unwrap_or_default();
            for (index, real) in created.iter().enumerate() {
                text = text.replace(real, &format!("job-<{index}>"));
            }
            serde_json::from_str(&text).unwrap_or(Value::Null)
        })
        .collect();

    let expected = case.get("results").cloned().unwrap_or(Value::Null);
    compare(
        &format!("{id} · 序列回执"),
        &Value::Array(remapped),
        &normalizer.value(&expected),
        failures,
    );
    let tree = snapshot_tree(&workspace, false);
    let expected_tree = case.get("tree").cloned().unwrap_or(Value::Null);
    compare(
        &format!("{id} · 文件树"),
        &Value::Array(tree),
        &expected_tree,
        failures,
    );

    for job in manager.list() {
        let _ = manager.kill(&job.id);
    }
    let _ = std::fs::remove_dir_all(&workspace);
}

fn run_group(group: &str) -> usize {
    let _guard = serial();
    let fixture = load(group);
    // 两侧必须用同一份 rg（Node 从 @vscode/ripgrep 解析，Rust 没有这个模块）。
    // 录像里记的是录制机的绝对路径，换台机器（CI）就不存在了，先按仓库布局找回同一份。
    if let Some(rg) = fixture.meta.get("ripgrepPath").and_then(Value::as_str) {
        unsafe { std::env::set_var("MEOWCODE_RIPGREP_PATH", resolve_ripgrep(rg)) };
    }
    // 码页同理：录像在中文 Windows 上录，CI 是 en-US。回放固定成录像的码页。
    meow_tool_exec::encoding::set_legacy_output_label_for_tests(
        fixture
            .meta
            .get("legacyOutputLabel")
            .and_then(Value::as_str),
    );
    let mut failures: Vec<String> = Vec::new();
    for case in &fixture.cases {
        match case.get("kind").and_then(Value::as_str).unwrap_or("") {
            "pure" => {
                let id = case.get("id").and_then(Value::as_str).unwrap_or("?");
                let actual = run_pure(case);
                let expected = case.get("output").cloned().unwrap_or(Value::Null);
                compare(id, &actual, &expected, &mut failures);
            }
            "tool" => run_tool_case(&fixture, case, &mut failures),
            "sequence" => run_sequence_case(&fixture, case, &mut failures),
            other => failures.push(format!("未知用例类型：{other}")),
        }
    }
    let total = fixture.cases.len();
    if failures.is_empty() {
        println!("{group}: {total} 条全部一致");
    } else {
        panic!(
            "{group}: {}/{total} 条不一致\n{}",
            failures.len(),
            failures.join("\n")
        );
    }
    total
}

#[test]
fn pure_logic_contract() {
    assert!(run_group("pure") > 0);
}

#[test]
fn run_command_contract() {
    assert!(run_group("run-command") > 0);
}

#[test]
fn run_command_sandbox_contract() {
    assert!(run_group("run-command-sandbox") > 0);
}

#[test]
fn job_contract() {
    assert!(run_group("job") > 0);
}

#[test]
fn run_code_contract() {
    assert!(run_group("run-code") > 0);
}
