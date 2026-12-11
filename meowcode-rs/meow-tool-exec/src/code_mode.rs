//! PTC 式 code mode（`run_code`）：模型写一段异步 JS，在受限 JS 引擎里执行，
//! 代码内部通过 `meow.*` 桥调用宿主工具。
//!
//! 省 Token 语义：子工具调用的中间结果只留在沙箱内存和执行日志里，**绝不进模型上下文**；
//! 只有最终 return 值（截断后）进入对话。
//!
//! 桥分两级：
//! - 只读（read / readMany / grep / glob / listDir）：沙箱自己实现，零审批；
//! - 宿主工具（write / edit / multiEdit / run）：交给 runtime 注入的 `hostToolBridge`，
//!   走与普通工具调用完全相同的路径守卫与审批。没有注入桥时这四个方法直接报错，不静默降级。
//!
//! # 与 Node `vm` 的口径差异（都在这里挑明，不靠「看起来差不多」）
//!
//! - 引擎是 QuickJS 而不是 V8。**没有第二个宿主 realm 可泄漏**：Node 的 `vm` 需要
//!   `Object.create(null)` 载体 + `codeGeneration: {strings:false}` 才能挡住
//!   `fn.constructor("return process")()`；这里引擎里根本没有 `require` / `process` /
//!   `fetch`，同样的写法只会得到 ReferenceError。执行前仍会把 `eval` / `Function` 置空，
//!   把「字符串生成代码」这条路也堵上。
//! - 同步死循环由中断处理器兜住，错误文案按 Node 的 `Script execution timed out after
//!   Nms` 归一（QuickJS 自己的中断错误文案不同，模型看到的回执必须一致）。
//! - 宿主桥是同步调用的（Node 那边是 Promise）。只读桥与宿主桥的**顺序**因此是确定的，
//!   `readMany` 的日志顺序与 Node 的 `Promise.all` 一致（Node 侧实测也是入参顺序）。
//! - JS 引擎自身的报错文案（SyntaxError / ReferenceError 的措辞）与 V8 不同，
//!   契约矩阵刻意不覆盖这一类。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rquickjs::promise::PromiseState;
use rquickjs::{Context, Function, Object, Promise, Runtime, Value};
use serde_json::{Map, Value as Json, json};

use meow_patch::read_text::read_text_file;
use meow_patch::text::{ReadTextOutcome, TextFailure};

pub const CODE_MODE_TIMEOUT_MS: u64 = 30_000;
/// 最终返回值进入对话的上限；超出截断（完整值在日志里，可按需续读）。
pub const CODE_MODE_MAX_RESULT_CHARS: usize = 12_000;
/// 沙箱内单文件读取上限：够分析用，又不至于让一段代码把巨型文件拖进内存。
pub const CODE_MODE_MAX_READ_CHARS: usize = 200_000;
/// 内部工具调用次数上限：防失控循环刷桥。
pub const CODE_MODE_MAX_CALLS: usize = 200;
pub const CODE_MODE_MAX_LOG_CHARS: usize = 40_000;
const CONSOLE_TAIL_LINES: usize = 8;

/// 目录列举时跳过的条目名（与 `paths.ts` 的 `IGNORED_ENTRY_NAMES` 同一份视图）。
const IGNORED_ENTRY_NAMES: &[&str] = &[
    ".git",
    ".hg",
    ".svn",
    ".meowcode",
    "node_modules",
    "dist",
    "build",
    "out",
    ".venv",
    "venv",
    "__pycache__",
    "target",
    ".next",
    ".turbo",
    ".cache",
];

/// 沙箱内的桥 / console 工厂：必须在引擎 realm 里创建宿主函数的包装器。
///
/// 与 Node 逐字节同一份源码：宿主函数只存在于闭包里，跨边界只传 JSON 字符串。
const SANDBOX_FACTORY_SOURCE: &str = r#"(hostCall, hostLog) => {
  "use strict";
  const requirePayload = (raw) => {
    const result = JSON.parse(raw);
    if (!result || result.ok !== true) {
      throw new Error(result && result.error ? String(result.error) : "meow: host call failed");
    }
    return result.value;
  };
  const call = (method) => async (...args) => {
    let payload;
    try {
      payload = JSON.stringify({ method, args });
    } catch {
      throw new Error("meow: arguments are not JSON-serializable.");
    }
    return requirePayload(await hostCall(payload));
  };
  const meow = Object.create(null);
  for (const name of ["read", "readMany", "grep", "glob", "listDir", "write", "edit", "multiEdit", "run"]) {
    meow[name] = call(name);
  };
  const log = (prefix) => (...args) => {
    const parts = [];
    for (const item of args) {
      try {
        if (typeof item === "string") {
          parts.push(item.slice(0, 500));
        } else {
          const text = JSON.stringify(item);
          parts.push(text === undefined ? String(item) : text.slice(0, 500));
        }
      } catch {
        parts.push("[unprintable]");
      }
    }
    hostLog(prefix + parts.join(" ").slice(0, 4000));
  };
  const contextConsole = Object.create(null);
  contextConsole.log = log("console: ");
  contextConsole.info = log("console: ");
  contextConsole.warn = log("console.warn: ");
  contextConsole.error = log("console.error: ");
  return { meow, console: contextConsole };
}"#;

/// 外层包装：与 Node 一样把代码包成 `(async () => { ... })()`，
/// 再把结果 / 错误归一成宿主能直接读的对象（`{ok, serialized}` / `{ok:false, message}`）。
///
/// 归一化放在 JS 里做，是为了让 `instanceof Error`、`String(value)`、`JSON.stringify`
/// 的语义与 Node 完全一致（这些正是 `finishError` / `serializeResultValue` 的口径）。
const RUNNER_PRELUDE: &str = r#"const __meowSerialize = (value) => {
  if (typeof value === "string") return value;
  if (value === undefined) return "(no return value)";
  try {
    const json = JSON.stringify(value);
    return json === undefined ? String(value) : json;
  } catch {
    return String(value);
  }
};
"#;

const RUNNER_SUFFIX: &str = r#".then(
  (v) => ({ ok: true, serialized: __meowSerialize(v) }),
  (e) => ({ ok: false, message: (e instanceof Error) ? `${e.name}: ${e.message}` : String(e) })
)"#;

/// `CodeModeResult`
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodeModeResult {
    pub output: String,
    pub ok: bool,
}

/// 宿主工具执行结果：与普通工具调用同一套 ok / output 语义。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostToolResult {
    pub ok: bool,
    pub output: String,
}

/// 宿主工具桥：runtime 注入，负责路径守卫、审批与真实执行。
/// tool 取值固定为 write_file / edit_file / multi_edit / run_command。
pub type HostToolBridge =
    Arc<dyn Fn(&str, Map<String, Json>) -> Result<HostToolResult, String> + Send + Sync>;

/// `runCodeInSandbox(input)`
pub struct CodeModeInput {
    pub workspace: PathBuf,
    pub code: String,
    pub allow_outside_workspace: bool,
    pub aborted: Option<Arc<AtomicBool>>,
    /// 宿主写 / 命令桥；缺省时 meow.write/edit/multiEdit/run 直接报错（只读上下文）
    pub host_tool_bridge: Option<HostToolBridge>,
    /// 测试覆盖用：默认 `CODE_MODE_TIMEOUT_MS`
    pub timeout_ms: Option<u64>,
}

struct Shared {
    workspace: PathBuf,
    allow_outside: bool,
    host: Option<HostToolBridge>,
    log_lines: Mutex<Vec<String>>,
    calls: Mutex<usize>,
    started_at: Instant,
    deadline: Instant,
    budget_ms: u64,
    aborted: Option<Arc<AtomicBool>>,
}

impl Shared {
    fn push_log(&self, line: String) {
        let mut guard = self.log_lines.lock().unwrap_or_else(|p| p.into_inner());
        if guard.len() < 400 {
            guard.push(line);
        }
    }

    fn calls(&self) -> usize {
        *self.calls.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// 每次桥调用前的预算闸：外部中止 / 墙钟超限 / 调用数超限都会抛进沙箱代码。
    fn assert_budget(&self) -> Result<(), String> {
        if self
            .aborted
            .as_ref()
            .map(|flag| flag.load(Ordering::SeqCst))
            .unwrap_or(false)
        {
            return Err("run_code aborted.".to_string());
        }
        if Instant::now() >= self.deadline {
            return Err(format!(
                "run_code {}s time budget exhausted.",
                js_round(self.budget_ms as f64 / 1000.0)
            ));
        }
        let mut calls = self.calls.lock().unwrap_or_else(|p| p.into_inner());
        *calls += 1;
        if *calls > CODE_MODE_MAX_CALLS {
            return Err(format!(
                "run_code internal call cap ({CODE_MODE_MAX_CALLS}) reached."
            ));
        }
        Ok(())
    }

    fn seconds(&self) -> String {
        let elapsed = self.started_at.elapsed().as_secs_f64();
        format!("{elapsed:.1}")
    }
}

fn js_round(value: f64) -> i64 {
    (value + 0.5).floor() as i64
}

fn require_string(value: &Json, label: &str) -> Result<String, String> {
    let text = match value {
        Json::String(text) => text.clone(),
        _ => String::new(),
    };
    if meow_context::js::trim_js(&text).is_empty() {
        return Err(format!("meow: {label} expects a non-empty string."));
    }
    Ok(text)
}

fn describe_read_failure(target: &str, reason: TextFailure, size: u64) -> String {
    match reason {
        TextFailure::Missing => format!("meow.read: file not found: {target}"),
        TextFailure::Directory => format!("meow.read: {target} is a directory, not a file."),
        TextFailure::Binary => {
            format!("meow.read: {target} looks like a binary file; only UTF-8 text is supported.")
        }
        TextFailure::NotUtf8 => format!("meow.read: {target} is not valid UTF-8 text."),
        TextFailure::TooLarge => {
            format!("meow.read: {target} is {size} bytes, above the text reader limit.")
        }
    }
}

fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

fn slice_head_utf16(text: &str, keep: usize) -> String {
    let units: Vec<u16> = text.encode_utf16().collect();
    String::from_utf16_lossy(&units[..keep.min(units.len())])
}

fn read_one(shared: &Shared, target: &str) -> Result<String, String> {
    let file = meow_patch::resolve_tool_path(&shared.workspace, target, shared.allow_outside)?;
    let outcome = read_text_file(&file, true).map_err(|error| error.to_string())?;
    let content = match outcome {
        ReadTextOutcome::Failed { reason, size } => {
            return Err(describe_read_failure(target, reason, size));
        }
        ReadTextOutcome::Ok { file } => file.content,
    };
    let mut content = content;
    if utf16_len(&content) > CODE_MODE_MAX_READ_CHARS {
        content = format!(
            "{}\n... [truncated at {CODE_MODE_MAX_READ_CHARS} chars]",
            slice_head_utf16(&content, CODE_MODE_MAX_READ_CHARS)
        );
    }
    // 与 read_file 同口径登记读取：沙箱看过这一版，后续 edit 的过期检查才有基准
    crate::read_state::record_read(&file);
    Ok(content)
}

fn run_host(
    shared: &Shared,
    label: &str,
    tool: &str,
    args: Map<String, Json>,
) -> Result<Json, String> {
    shared.assert_budget()?;
    let Some(host) = shared.host.as_ref() else {
        return Err(format!(
            "meow.{label}: host write/command tools are unavailable in this context (read-only run_code)."
        ));
    };
    let result = host(tool, args.clone())?;
    // `String(args.path ?? args.command ?? "")`：`??` 把 null 也算缺省
    let marker = args
        .get("path")
        .filter(|value| !value.is_null())
        .or_else(|| args.get("command").filter(|value| !value.is_null()))
        .map(js_string_of)
        .unwrap_or_default();
    shared.push_log(format!(
        "{label}({marker}) -> {}",
        if result.ok { "ok" } else { "failed" }
    ));
    Ok(json!({ "ok": result.ok, "output": result.output }))
}

/// Node 的 fs 错误文案：`ENOENT: no such file or directory, scandir '<path>'`。
///
/// Rust 的 `io::Error::to_string()` 只有系统文案，模型看到的回执必须和 Node 一致。
fn node_fs_error(error: &std::io::Error, syscall: &str, path: &str) -> String {
    // `realpath` 在 Rust 侧给出 `\?\C:\...`；Node 的 `fs.realpath` 不带这个前缀
    let path = path.strip_prefix(r"\\?\").unwrap_or(path);
    let (code, message) = match error.kind() {
        std::io::ErrorKind::NotFound => ("ENOENT", "no such file or directory"),
        std::io::ErrorKind::PermissionDenied => ("EACCES", "permission denied"),
        std::io::ErrorKind::NotADirectory => ("ENOTDIR", "not a directory"),
        std::io::ErrorKind::AlreadyExists => ("EEXIST", "file already exists"),
        _ => return error.to_string(),
    };
    format!("{code}: {message}, {syscall} '{path}'")
}

fn js_string_of(value: &Json) -> String {
    match value {
        Json::Null => String::new(),
        Json::String(text) => text.clone(),
        Json::Bool(flag) => flag.to_string(),
        Json::Number(number) => {
            meow_context::js::number_to_string(number.as_f64().unwrap_or(f64::NAN))
        }
        other => meow_context::js::stringify(other),
    }
}

/// 桥方法的真实实现；`method` 必须是九个白名单方法之一。
fn dispatch(shared: &Shared, method: &str, args: &[Json]) -> Result<Json, String> {
    match method {
        "read" => {
            shared.assert_budget()?;
            let target = require_string(args.first().unwrap_or(&Json::Null), "read(path)")?;
            let content = read_one(shared, &target)?;
            shared.push_log(format!("read({target}) -> {} chars", utf16_len(&content)));
            Ok(Json::String(content))
        }
        "readMany" => {
            shared.assert_budget()?;
            let Some(Json::Array(items)) = args.first() else {
                return Err("meow.readMany expects an array of path strings.".to_string());
            };
            let list: Vec<String> = items.iter().take(50).map(js_string_of).collect();
            let mut results: Vec<Json> = Vec::with_capacity(list.len());
            for target in list {
                match read_one(shared, &target) {
                    Ok(content) => {
                        shared.push_log(format!(
                            "readMany -> {target}: {} chars",
                            utf16_len(&content)
                        ));
                        let mut item = Map::new();
                        item.insert("path".to_string(), Json::String(target));
                        item.insert("content".to_string(), Json::String(content));
                        results.push(Json::Object(item));
                    }
                    Err(message) => {
                        shared.push_log(format!("readMany -> {target}: ERROR {message}"));
                        let mut item = Map::new();
                        item.insert("path".to_string(), Json::String(target));
                        item.insert("error".to_string(), Json::String(message));
                        results.push(Json::Object(item));
                    }
                }
            }
            Ok(Json::Array(results))
        }
        "grep" => {
            shared.assert_budget()?;
            let pattern = require_string(args.first().unwrap_or(&Json::Null), "grep(pattern)")?;
            let opts = args.get(1).cloned().unwrap_or(Json::Object(Map::new()));
            let path = opts
                .get("path")
                .and_then(Json::as_str)
                .filter(|value| !meow_context::js::trim_js(value).is_empty())
                .unwrap_or(".")
                .to_string();
            let max_results = opts
                .get("maxResults")
                .filter(|value| value.is_number())
                .cloned();
            let matches = crate::search::grep_matches(
                &shared.workspace,
                &path,
                &pattern,
                crate::search::GrepOptions {
                    fixed: Some(opts.get("fixed").and_then(Json::as_bool) == Some(true)),
                    case_sensitive: Some(
                        opts.get("caseSensitive").and_then(Json::as_bool) != Some(false),
                    ),
                    max_results,
                },
                shared.allow_outside,
            )?;
            shared.push_log(format!(
                "grep({}) -> {} matches",
                slice_head_utf16(
                    &meow_context::js::stringify(&Json::String(pattern.clone())),
                    120
                ),
                matches.len()
            ));
            Ok(serde_json::to_value(matches).unwrap_or(Json::Array(Vec::new())))
        }
        "glob" => {
            shared.assert_budget()?;
            let pattern = require_string(args.first().unwrap_or(&Json::Null), "glob(pattern)")?;
            let opts = args.get(1).cloned().unwrap_or(Json::Object(Map::new()));
            let path = opts
                .get("path")
                .and_then(Json::as_str)
                .filter(|value| !meow_context::js::trim_js(value).is_empty())
                .unwrap_or(".")
                .to_string();
            let max_results = opts
                .get("maxResults")
                .filter(|value| value.is_number())
                .cloned();
            let files = crate::search::glob_paths(
                &shared.workspace,
                &path,
                &pattern,
                max_results.as_ref(),
                shared.allow_outside,
            )?;
            shared.push_log(format!(
                "glob({}) -> {} paths",
                slice_head_utf16(
                    &meow_context::js::stringify(&Json::String(pattern.clone())),
                    120
                ),
                files.len()
            ));
            Ok(Json::Array(files.into_iter().map(Json::String).collect()))
        }
        "listDir" => {
            shared.assert_budget()?;
            let target = args
                .first()
                .and_then(Json::as_str)
                .filter(|value| !meow_context::js::trim_js(value).is_empty())
                .unwrap_or(".")
                .to_string();
            let dir =
                meow_patch::resolve_tool_path(&shared.workspace, &target, shared.allow_outside)?;
            let mut entries: Vec<(String, bool)> = Vec::new();
            let read = std::fs::read_dir(&dir)
                .map_err(|error| node_fs_error(&error, "scandir", &dir.to_string_lossy()))?;
            for entry in read.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if IGNORED_ENTRY_NAMES.contains(&name.as_str()) {
                    continue;
                }
                let is_dir = entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false);
                entries.push((name, is_dir));
            }
            // `localeCompare(..., { sensitivity: "base" })`：忽略大小写，同级保持原顺序
            entries.sort_by_key(|entry| entry.0.to_lowercase());
            let visible: Vec<Json> = entries
                .into_iter()
                .map(|(name, is_dir)| {
                    let mut item = Map::new();
                    item.insert("name".to_string(), Json::String(name));
                    item.insert(
                        "type".to_string(),
                        Json::String(if is_dir { "dir" } else { "file" }.to_string()),
                    );
                    Json::Object(item)
                })
                .collect();
            // `String(target ?? ".")`：null / undefined 都落到 "."
            let label = match args.first() {
                None | Some(Json::Null) => ".".to_string(),
                Some(other) => js_string_of(other),
            };
            shared.push_log(format!("listDir({label}) -> {} entries", visible.len()));
            Ok(Json::Array(visible))
        }
        "write" => {
            let target = require_string(args.first().unwrap_or(&Json::Null), "write(path)")?;
            let content = match args.get(1) {
                Some(Json::String(text)) => text.clone(),
                Some(other) => js_string_of(other),
                None => String::new(),
            };
            let opts = args.get(2).cloned().unwrap_or(Json::Object(Map::new()));
            let mut payload = Map::new();
            payload.insert("path".to_string(), Json::String(target));
            payload.insert("content".to_string(), Json::String(content));
            if opts.get("force").and_then(Json::as_bool) == Some(true) {
                payload.insert("force".to_string(), Json::Bool(true));
            }
            run_host(shared, "write", "write_file", payload)
        }
        "edit" => {
            let target = require_string(args.first().unwrap_or(&Json::Null), "edit(path)")?;
            let old_string = require_string(args.get(1).unwrap_or(&Json::Null), "edit(oldString)")?;
            let new_string = match args.get(2) {
                Some(Json::String(text)) => text.clone(),
                Some(other) => js_string_of(other),
                None => String::new(),
            };
            let opts = args.get(3).cloned().unwrap_or(Json::Object(Map::new()));
            let mut payload = Map::new();
            payload.insert("path".to_string(), Json::String(target));
            payload.insert("oldString".to_string(), Json::String(old_string));
            payload.insert("newString".to_string(), Json::String(new_string));
            if opts.get("replaceAll").and_then(Json::as_bool) == Some(true) {
                payload.insert("replaceAll".to_string(), Json::Bool(true));
            }
            run_host(shared, "edit", "edit_file", payload)
        }
        "multiEdit" => {
            let Some(Json::Array(edits)) = args.first() else {
                return Err(
                    "meow.multiEdit expects a non-empty array of { path, oldString, newString }."
                        .to_string(),
                );
            };
            if edits.is_empty() {
                return Err(
                    "meow.multiEdit expects a non-empty array of { path, oldString, newString }."
                        .to_string(),
                );
            }
            let mut payload = Map::new();
            payload.insert(
                "edits".to_string(),
                Json::Array(
                    edits
                        .iter()
                        .take(50)
                        .map(|item| match item {
                            Json::Object(map) => Json::Object(map.clone()),
                            other => other.clone(),
                        })
                        .collect(),
                ),
            );
            run_host(shared, "multiEdit", "multi_edit", payload)
        }
        "run" => {
            let command = require_string(args.first().unwrap_or(&Json::Null), "run(command)")?;
            let mut payload = Map::new();
            payload.insert("command".to_string(), Json::String(command));
            run_host(shared, "run", "run_command", payload)
        }
        other => Err(format!("meow: unknown method {other}.")),
    }
}

/// 宿主 dispatcher：只接受 / 返回 JSON 字符串，宿主函数与对象完全不进入引擎 realm。
fn dispatch_host_call(shared: &Shared, payload: &str) -> String {
    let outcome = (|| -> Result<Json, String> {
        let request: Json =
            serde_json::from_str(payload).map_err(|_| "meow: invalid call payload.".to_string())?;
        let method = request
            .get("method")
            .and_then(Json::as_str)
            .unwrap_or("")
            .to_string();
        let args: Vec<Json> = match request.get("args") {
            Some(Json::Array(items)) => items.clone(),
            _ => Vec::new(),
        };
        dispatch(shared, &method, &args)
    })();
    match outcome {
        Ok(value) => json!({ "ok": true, "value": value }).to_string(),
        Err(message) => json!({ "ok": false, "error": message }).to_string(),
    }
}

/// 执行日志落盘到与工具输出同一目录；失败不影响主结果（返回 `None` 表示无日志可提）。
fn persist_log(workspace: &Path, lines: &[String]) -> Option<String> {
    if lines.is_empty() {
        return None;
    }
    let mut text = lines.join("\n");
    if utf16_len(&text) > CODE_MODE_MAX_LOG_CHARS {
        text = format!(
            "{}\n... [log truncated]",
            slice_head_utf16(&text, CODE_MODE_MAX_LOG_CHARS)
        );
    }
    let saved = meow_tool_core::persist_tool_output(workspace, "run_code", &text).ok()?;
    // 与其它工具输出共用 7 天保留策略：persist_tool_output 落盘后已经顺带清理
    Some(saved)
}

/// `runCodeInSandbox(input)`
pub fn run_code_in_sandbox(input: CodeModeInput) -> CodeModeResult {
    let budget_ms = input.timeout_ms.unwrap_or(CODE_MODE_TIMEOUT_MS);
    let started_at = Instant::now();
    let deadline = started_at + Duration::from_millis(budget_ms);
    let shared = Arc::new(Shared {
        workspace: input.workspace.clone(),
        allow_outside: input.allow_outside_workspace,
        host: input.host_tool_bridge.clone(),
        log_lines: Mutex::new(Vec::new()),
        calls: Mutex::new(0),
        started_at,
        deadline,
        budget_ms,
        aborted: input.aborted.clone(),
    });

    let interrupted = Arc::new(AtomicBool::new(false));
    let runtime = match Runtime::new() {
        Ok(runtime) => runtime,
        Err(error) => return finish_error(&shared, format!("Error: {error}")),
    };
    {
        let interrupted = Arc::clone(&interrupted);
        runtime.set_interrupt_handler(Some(Box::new(move || {
            if Instant::now() >= deadline {
                interrupted.store(true, Ordering::SeqCst);
                return true;
            }
            false
        })));
    }
    let context = match Context::full(&runtime) {
        Ok(context) => context,
        Err(error) => return finish_error(&shared, format!("Error: {error}")),
    };

    let source = format!(
        "{RUNNER_PRELUDE}(async () => {{\n{}\n}})(){RUNNER_SUFFIX}",
        input.code
    );

    let outcome = context.with(|ctx| -> Result<Outcome, String> {
        // 宿主函数只以 JSON 字符串跨越边界
        let host_shared = Arc::clone(&shared);
        let host_call = Function::new(
            ctx.clone(),
            move |payload: Value<'_>| -> rquickjs::Result<String> {
                let text = match payload.as_string() {
                    Some(value) => value.to_string()?,
                    None => {
                        return Ok(
                            json!({ "ok": false, "error": "meow: invalid call payload." })
                                .to_string(),
                        );
                    }
                };
                Ok(dispatch_host_call(&host_shared, &text))
            },
        )
        .map_err(|error| error.to_string())?;
        let log_shared = Arc::clone(&shared);
        let host_log = Function::new(
            ctx.clone(),
            move |line: Value<'_>| -> rquickjs::Result<()> {
                if let Some(value) = line.as_string() {
                    let text = value.to_string()?;
                    log_shared.push_log(text);
                }
                Ok(())
            },
        )
        .map_err(|error| error.to_string())?;

        let factory: Value = ctx
            .eval(SANDBOX_FACTORY_SOURCE)
            .map_err(|error| format!("Error: {error}"))?;
        let factory: Function = factory.as_function().cloned().ok_or_else(|| {
            "Error: run_code_bridge.js did not evaluate to a function".to_string()
        })?;
        let globals = ctx.globals();
        let runtime_globals: Object = factory
            .call((host_call, host_log))
            .map_err(|error| format!("Error: {error}"))?;
        let meow: Value = runtime_globals
            .get("meow")
            .map_err(|error| error.to_string())?;
        let console: Value = runtime_globals
            .get("console")
            .map_err(|error| error.to_string())?;
        globals
            .set("meow", meow)
            .map_err(|error| error.to_string())?;
        globals
            .set("console", console)
            .map_err(|error| error.to_string())?;

        // 与 Node 的 `codeGeneration: { strings: false, wasm: false }` 同口径：
        // 字符串生成代码这条路直接堵死。
        let _ =
            ctx.eval::<Value, _>("globalThis.eval = undefined; globalThis.Function = undefined;");

        let promise_value: Value = match ctx.eval(source.as_str()) {
            Ok(value) => value,
            // 同步死循环：中断处理器在 deadline 上掐断 eval。Node 的 vm 在这里抛
            // `Script execution timed out after Nms`，不能当语法错误报。
            Err(_) if interrupted.load(Ordering::SeqCst) => return Ok(Outcome::SyncTimeout),
            Err(_) => return Ok(Outcome::CompileError),
        };
        let promise = Promise::from_value(promise_value)
            .map_err(|_| "Error: run_code.js did not evaluate to a promise".to_string())?;

        loop {
            // `drain_jobs` 遇到抛错的 job 会返回 JobError，队列里剩下的下次接着跑
            let _ = ctx.drain_jobs();
            match promise.state() {
                PromiseState::Resolved => break,
                PromiseState::Rejected => break,
                PromiseState::Pending => {}
            }
            if Instant::now() >= deadline {
                return Ok(Outcome::Timeout);
            }
            // 队列已空但 promise 还挂着：没有任何东西能推进它，只能等墙钟预算
            std::thread::sleep(Duration::from_millis(5));
        }
        let object: Object = promise
            .result::<Object>()
            .and_then(|value| value.ok())
            .ok_or_else(|| "Error: run_code produced no result".to_string())?;
        let ok: bool = object
            .get("ok")
            .map_err(|error| format!("Error: {error}"))?;
        let key = if ok { "serialized" } else { "message" };
        let text: String = object.get(key).map_err(|error| format!("Error: {error}"))?;
        Ok(Outcome::Settled { ok, text })
    });

    match outcome {
        Err(message) => finish_error(&shared, message),
        Ok(Outcome::CompileError) => finish_error(&shared, compile_error_message(&shared)),
        Ok(Outcome::SyncTimeout) => finish_error(
            &shared,
            format!("Error: Script execution timed out after {budget_ms}ms"),
        ),
        Ok(Outcome::Timeout) => finish_error(
            &shared,
            format!(
                "Error: run_code exceeded the {}s limit",
                js_round(budget_ms as f64 / 1000.0)
            ),
        ),
        Ok(Outcome::Settled { ok, text }) => {
            if interrupted.load(Ordering::SeqCst) {
                return finish_error(
                    &shared,
                    format!("Error: Script execution timed out after {budget_ms}ms"),
                );
            }
            if !ok {
                return finish_error(&shared, text);
            }
            let log_path = {
                let lines = shared
                    .log_lines
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .clone();
                persist_log(&shared.workspace, &lines)
            };
            let clamped = if utf16_len(&text) > CODE_MODE_MAX_RESULT_CHARS {
                format!(
                    "{}\n... [returned value truncated at {CODE_MODE_MAX_RESULT_CHARS} chars{}]",
                    slice_head_utf16(&text, CODE_MODE_MAX_RESULT_CHARS),
                    log_path
                        .as_ref()
                        .map(|path| format!("; full log: {path}"))
                        .unwrap_or_default()
                )
            } else {
                text
            };
            CodeModeResult {
                ok: true,
                output: format!(
                    "[run_code] {} internal call(s) in {}s; internal outputs stayed out of context{}\n{}",
                    shared.calls(),
                    shared.seconds(),
                    log_path
                        .as_ref()
                        .map(|path| format!("; log: {path}"))
                        .unwrap_or_default(),
                    clamped
                ),
            }
        }
    }
}

enum Outcome {
    CompileError,
    SyncTimeout,
    Timeout,
    Settled { ok: bool, text: String },
}

fn compile_error_message(shared: &Shared) -> String {
    format!(
        "SyntaxError: run_code failed to compile after {}s",
        shared.seconds()
    )
}

fn finish_error(shared: &Shared, message: String) -> CodeModeResult {
    let log_path = {
        let lines = shared
            .log_lines
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        persist_log(&shared.workspace, &lines)
    };
    let tail = {
        let lines = shared.log_lines.lock().unwrap_or_else(|p| p.into_inner());
        let start = lines.len().saturating_sub(CONSOLE_TAIL_LINES);
        lines[start..].join("\n")
    };
    CodeModeResult {
        ok: false,
        output: format!(
            "[run_code] failed after {} internal call(s) in {}s: {}{}{}",
            shared.calls(),
            shared.seconds(),
            message,
            if tail.is_empty() {
                String::new()
            } else {
                format!("\nRecent sandbox output:\n{tail}")
            },
            log_path
                .map(|path| format!("\nFull log: {path}"))
                .unwrap_or_default()
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_workspace(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("meow-code-mode-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::canonicalize(&dir).unwrap()
    }

    fn run(workspace: &Path, code: &str) -> CodeModeResult {
        run_code_in_sandbox(CodeModeInput {
            workspace: workspace.to_path_buf(),
            code: code.to_string(),
            allow_outside_workspace: false,
            aborted: None,
            host_tool_bridge: None,
            timeout_ms: Some(5_000),
        })
    }

    #[test]
    fn returns_a_string_verbatim() {
        let workspace = temp_workspace("string");
        let result = run(&workspace, "return \"hello\";");
        assert!(result.ok, "{}", result.output);
        assert!(
            result
                .output
                .starts_with("[run_code] 0 internal call(s) in ")
        );
        assert!(
            result
                .output
                .ends_with("; internal outputs stayed out of context\nhello")
        );
        let _ = std::fs::remove_dir_all(&workspace);
    }

    #[test]
    fn undefined_return_value_is_spelled_out() {
        let workspace = temp_workspace("undefined");
        let result = run(&workspace, "const x = 1;");
        assert!(result.ok);
        assert!(result.output.ends_with("(no return value)"));
        let _ = std::fs::remove_dir_all(&workspace);
    }

    #[test]
    fn objects_are_json_stringified() {
        let workspace = temp_workspace("object");
        let result = run(&workspace, "return { a: 1, b: [2, 3] };");
        assert!(result.ok);
        assert!(result.output.ends_with(r#"{"a":1,"b":[2,3]}"#));
        let _ = std::fs::remove_dir_all(&workspace);
    }

    #[test]
    fn meow_read_returns_file_content() {
        let workspace = temp_workspace("read");
        std::fs::write(workspace.join("a.txt"), "content").unwrap();
        let result = run(&workspace, "return await meow.read(\"a.txt\");");
        assert!(result.ok, "{}", result.output);
        assert!(result.output.ends_with("\ncontent"));
        let _ = std::fs::remove_dir_all(&workspace);
    }

    #[test]
    fn missing_files_produce_the_node_wording() {
        let workspace = temp_workspace("missing");
        let result = run(&workspace, "return await meow.read(\"nope.txt\");");
        assert!(!result.ok);
        assert!(
            result
                .output
                .contains("Error: meow.read: file not found: nope.txt")
        );
        let _ = std::fs::remove_dir_all(&workspace);
    }

    #[test]
    fn host_bridge_is_required_for_write() {
        let workspace = temp_workspace("nobridge");
        let result = run(&workspace, "return await meow.write(\"a.txt\", \"x\");");
        assert!(!result.ok);
        assert!(
            result
                .output
                .contains("host write/command tools are unavailable")
        );
        let _ = std::fs::remove_dir_all(&workspace);
    }

    #[test]
    fn unknown_methods_are_rejected() {
        let workspace = temp_workspace("unknown");
        // `meow` 是空原型对象，只有九个白名单方法；调用别的名字在引擎里就是「不是函数」
        let result = run(&workspace, "return await meow.nope();");
        assert!(!result.ok);
        assert!(
            result
                .output
                .starts_with("[run_code] failed after 0 internal call(s) in ")
        );
        let _ = std::fs::remove_dir_all(&workspace);
    }

    #[test]
    fn console_lines_land_in_the_persisted_log() {
        let workspace = temp_workspace("console");
        let result = run(&workspace, "console.log(\"hi\", 1); return 1;");
        assert!(result.ok, "{}", result.output);
        assert!(
            result
                .output
                .contains("; log: .meowcode/tool-output/run_code-")
        );
        let _ = std::fs::remove_dir_all(&workspace);
    }

    #[test]
    fn empty_code_returns_no_value() {
        let workspace = temp_workspace("empty");
        let result = run(&workspace, "");
        assert!(result.ok, "{}", result.output);
        assert!(result.output.ends_with("(no return value)"));
        let _ = std::fs::remove_dir_all(&workspace);
    }

    #[test]
    fn sync_infinite_loops_report_the_vm_timeout_wording() {
        let workspace = temp_workspace("sync-timeout");
        let result = run_code_in_sandbox(CodeModeInput {
            workspace: workspace.clone(),
            code: "while (true) {}".to_string(),
            allow_outside_workspace: false,
            aborted: None,
            host_tool_bridge: None,
            timeout_ms: Some(200),
        });
        assert!(!result.ok, "{}", result.output);
        assert!(
            result
                .output
                .contains("Error: Script execution timed out after 200ms"),
            "{}",
            result.output
        );
        let _ = std::fs::remove_dir_all(&workspace);
    }
}
