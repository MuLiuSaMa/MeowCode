//! 其余内置工具的契约：`meowcode-rs/fixtures/tool-misc/`
//! （`node scripts/rust-tool-misc-contract.mjs record`）。
//!
//! Node 是唯一事实来源：录制脚本用 `executeTool` 在临时工作区 / 临时 git 仓库上跑矩阵，
//! 录下 `ToolResult` 与请求之后的文件树。这里按同一份 `cases.json` 物化同样的目录、
//! 跑同一个工具，然后**逐字节**比对序列化结果——键序、可选字段缺省、文件树内容与形状
//! 都是契约。失败时报首个差异的字节位置与前后文。
//!
//! # 确定性
//!
//! - 根目录固定在 `<tmp>/meow-tool-misc-contract`，与录制脚本完全一致（`git push/pull`
//!   的输出带远端绝对路径）；即便如此，比对前仍把根目录替换成 `<root>`。
//! - git 的 author/committer 姓名、邮箱与日期钉在进程环境里，写操作因此拿到稳定 SHA。
//! - `USERPROFILE` / `HOME` 指向用例的 home：user 层记忆走 `os.homedir()`，同时让 git
//!   找不到宿主全局配置。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use meow_tool_misc::misc::{
    ContextBreakdown, ContextMessageDetail, ContextStatusState, ContextUsage, DiagnosticsRequest,
    RejectionKind, ask_user_tool, context_status_output_for, diagnostics_request,
    format_tool_rejection, task_input_outcome, validate_context_status_input,
};
use meow_tool_misc::output::degrade_structured_output;
use meow_tool_misc::session_search::{SessionSearchOptions, run_session_search_tool};
use meow_tool_misc::web::{
    WebFetchOutcome, WebSearchResult, WebSearchUsage, WebSource, format_web_search_result,
    normalize_web_config, web_fetch_tool, web_search_tool,
};
use meow_tool_misc::{ToolContext, execute_tool};
use regex::Regex;
use serde::Deserialize;
use serde_json::{Map, Value};

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../fixtures/tool-misc");
const ROOT_TOKEN: &str = "<root>";
const DATE_TOKEN: &str = "<date>";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CasesFile {
    big_file_bytes: usize,
    cases: Vec<CaseSpec>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CaseSpec {
    name: String,
    kind: String,
    #[serde(default)]
    tool: Option<String>,
    #[serde(default)]
    input: Option<Value>,
    #[serde(default)]
    setup: Vec<SetupOp>,
    #[serde(default)]
    options: Options,
    // ---- 直接录制的纯逻辑用例 ----
    #[serde(default)]
    query: Option<String>,
    #[serde(default)]
    result: Option<Value>,
    #[serde(default)]
    max_results: Option<usize>,
    #[serde(default)]
    current: Option<Value>,
    #[serde(default)]
    patch: Option<Value>,
    #[serde(default)]
    output: Option<String>,
    #[serde(default)]
    spill_text: Option<String>,
    #[serde(default)]
    raw: Option<String>,
    #[serde(default)]
    usage: Option<Value>,
    #[serde(default)]
    state: Option<Value>,
    #[serde(default)]
    answers: Option<Vec<String>>,
    #[serde(default)]
    allow_outside_workspace: Option<bool>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct Options {
    #[serde(default)]
    web_search: Option<FakeSpec>,
    #[serde(default)]
    web_fetch: Option<FakeSpec>,
    #[serde(default)]
    session_search: Option<SessionSearchSpec>,
    #[serde(default)]
    allow_outside_workspace: bool,
    #[serde(default)]
    workspace_override: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct FakeSpec {
    kind: String,
    #[serde(default)]
    value: Option<Value>,
    #[serde(default)]
    message: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct SessionSearchSpec {
    #[serde(default)]
    missing_dir: bool,
    #[serde(default)]
    exclude_session_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "camelCase")]
enum SetupOp {
    Write { path: String, content: String },
    WriteBinary { path: String, base64: String },
    Remove { path: String },
    Mkdir { path: String },
    HomeWrite { path: String, content: String },
    SessionWrite { name: String, content: String },
    GitInit,
    Git { args: Vec<String> },
    RemoteInit,
    RemoteAdd { name: String },
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExpectedFile {
    cases: Vec<ExpectedCase>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExpectedCase {
    name: String,
    #[serde(default)]
    result: Option<Value>,
    #[serde(default)]
    value: Option<Value>,
    #[serde(default)]
    tree: Option<Value>,
    #[serde(default)]
    session_tree: Option<Value>,
}

// ---------------------------------------------------------------------------
// 逐字节比对的报错
// ---------------------------------------------------------------------------

/// 报首个差异的字节位置与前后文（前后各 120 字节，按字符边界切）。
fn diff_report(label: &str, expected: &str, actual: &str) -> String {
    if expected == actual {
        return format!("{label}: 一致");
    }
    let expected_bytes = expected.as_bytes();
    let actual_bytes = actual.as_bytes();
    let mut index = 0;
    while index < expected_bytes.len() && index < actual_bytes.len() {
        if expected_bytes[index] != actual_bytes[index] {
            break;
        }
        index += 1;
    }
    let window = |text: &str, at: usize| -> String {
        let start = floor_char_boundary(text, at.saturating_sub(120));
        let end = ceil_char_boundary(text, (at + 120).min(text.len()));
        text[start..end].to_owned()
    };
    format!(
        "{label} 在字节 {index} 处开始不同（期望 {} 字节 / 实际 {} 字节）\n  期望: …{}…\n  实际: …{}…",
        expected_bytes.len(),
        actual_bytes.len(),
        window(expected, index),
        window(actual, index)
    )
}

fn floor_char_boundary(text: &str, mut index: usize) -> usize {
    while index > 0 && !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

fn ceil_char_boundary(text: &str, mut index: usize) -> usize {
    while index < text.len() && !text.is_char_boundary(index) {
        index += 1;
    }
    index
}

/// 直接比两段已经序列化好的文本：主循环用它累积失败，而不是遇错就停。
fn push_diff(failures: &mut Vec<String>, label: &str, expected: &Value, actual: &Value) {
    let expected_text = serde_json::to_string(expected).expect("期望值必须能序列化");
    let actual_text = serde_json::to_string(actual).expect("实际值必须能序列化");
    if expected_text != actual_text {
        failures.push(diff_report(label, &expected_text, &actual_text));
    }
}

// ---------------------------------------------------------------------------
// 归一化（与录制脚本的 normalizeText 逐条对应）
// ---------------------------------------------------------------------------

struct Normalizer {
    root_variants: Vec<String>,
    stamp: Regex,
    json_error: Regex,
    created: Regex,
    today: String,
}

impl Normalizer {
    fn new(root: &Path) -> Self {
        let canonical = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        let mut variants: Vec<String> = vec![
            root.to_string_lossy().into_owned(),
            root.to_string_lossy().replace('\\', "/"),
            canonical.to_string_lossy().into_owned(),
            canonical.to_string_lossy().replace('\\', "/"),
        ];
        // 长的先替换：短前缀先替换会把长路径切碎
        variants.sort_by_key(|variant| std::cmp::Reverse(variant.len()));
        variants.dedup();
        Self {
            root_variants: variants,
            stamp: Regex::new(
                r"(\.meowcode[\\/]tool-output[\\/][A-Za-z0-9_.-]*?)-\d{4}-\d{2}-\d{2}T[\d-]+Z-[0-9a-f]{8}\.log",
            )
            .expect("落盘文件名正则"),
            json_error: Regex::new(r"tool arguments are not valid JSON \([^\n]*\)\.")
                .expect("JSON 报错正则"),
            created: Regex::new(r"(?m)^created: (\d{4}-\d{2}-\d{2})$").expect("created 正则"),
            today: today_utc(),
        }
    }

    fn text(&self, text: &str) -> String {
        let mut out = text.to_owned();
        for variant in &self.root_variants {
            out = out.replace(variant, ROOT_TOKEN);
        }
        out = self
            .stamp
            .replace_all(&out, "$1-<stamp>-<id>.log")
            .into_owned();
        self.json_error
            .replace_all(&out, "tool arguments are not valid JSON (<json-error>).")
            .into_owned()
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
                    out.insert(self.text(key), self.value(item));
                }
                Value::Object(out)
            }
            other => other.clone(),
        }
    }

    /// memory 的 created 取当天日期 → `<date>`；种子文件里的固定日期原样保留。
    fn memory_dates(&self, relative: &str, text: &str) -> String {
        if !relative.starts_with(".meowcode/memory/") {
            return text.to_owned();
        }
        let today = self.today.clone();
        self.created
            .replace_all(text, |caps: &regex::Captures<'_>| {
                if caps[1] == today {
                    format!("created: {DATE_TOKEN}")
                } else {
                    caps[0].to_owned()
                }
            })
            .into_owned()
    }
}

/// `new Date().toISOString().slice(0, 10)`（UTC）。
fn today_utc() -> String {
    let seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs() as i64)
        .unwrap_or_default();
    let days = seconds.div_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { year + 1 } else { year };
    format!("{year:04}-{month:02}-{day:02}")
}

// ---------------------------------------------------------------------------
// 文件树快照（与录制脚本的 snapshotTree 逐条对应）
// ---------------------------------------------------------------------------

fn fnv1a32(bytes: &[u8]) -> String {
    let mut hash: u32 = 0x811c_9dc5;
    for byte in bytes {
        hash ^= u32::from(*byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    format!("{hash:08x}")
}

fn snapshot_tree(
    root: &Path,
    skip: &[&str],
    big_file_bytes: usize,
    normalizer: &Normalizer,
) -> Value {
    let mut out = Map::new();
    walk(root, "", skip, big_file_bytes, normalizer, &mut out);
    Value::Object(out)
}

fn walk(
    dir: &Path,
    prefix: &str,
    skip: &[&str],
    big_file_bytes: usize,
    normalizer: &Normalizer,
    out: &mut Map<String, Value>,
) {
    let Ok(read) = std::fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<(String, PathBuf, bool)> = Vec::new();
    for entry in read.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if skip.contains(&name.as_str()) {
            continue;
        }
        let is_dir = entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false);
        entries.push((name, entry.path(), is_dir));
    }
    // JS 的 `a.name < b.name`：UTF-16 码元序，不是字节序
    entries.sort_by(|left, right| left.0.encode_utf16().cmp(right.0.encode_utf16()));

    for (name, full, is_dir) in entries {
        let relative = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}/{name}")
        };
        if is_dir {
            out.insert(normalizer.text(&relative), Value::Null);
            walk(&full, &relative, skip, big_file_bytes, normalizer, out);
            continue;
        }
        if !full.is_file() {
            continue;
        }
        let Ok(bytes) = std::fs::read(&full) else {
            continue;
        };
        let key = normalizer.text(&relative);
        let text = String::from_utf8(bytes.clone()).ok();
        match text {
            Some(text) if bytes.len() <= big_file_bytes => {
                let text = normalizer.memory_dates(&relative, &text);
                out.insert(key, Value::String(normalizer.text(&text)));
            }
            _ => {
                let mut entry = Map::new();
                entry.insert("bytes".to_owned(), Value::from(bytes.len()));
                entry.insert("fnv1a32".to_owned(), Value::String(fnv1a32(&bytes)));
                out.insert(key, Value::Object(entry));
            }
        }
    }
}

// ---------------------------------------------------------------------------
// setup（与录制脚本的 applySetup 逐条对应）
// ---------------------------------------------------------------------------

fn base64_decode(text: &str) -> Vec<u8> {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = Vec::new();
    let mut buffer: u32 = 0;
    let mut bits = 0u32;
    for byte in text.bytes() {
        if byte == b'=' || byte == b'\n' || byte == b'\r' {
            continue;
        }
        let Some(index) = TABLE.iter().position(|c| *c == byte) else {
            continue;
        };
        buffer = (buffer << 6) | index as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buffer >> bits) & 0xff) as u8);
        }
    }
    out
}

fn run_git(cwd: &Path, args: &[String]) {
    let mut command = Command::new("git");
    command
        .arg("--no-pager")
        .arg("-c")
        .arg("core.quotepath=false");
    command.args(args);
    command.current_dir(cwd);
    // setup 里的失败步骤（merge 冲突等）是有意为之：退出码不检查
    let _ = command.output();
}

fn write_file(path: &Path, content: &[u8]) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("创建父目录");
    }
    std::fs::write(path, content).expect("写文件");
}

fn apply_setup(dir: &Path, workspace: &Path, home: &Path, sessions: &Path, ops: &[SetupOp]) {
    for op in ops {
        match op {
            SetupOp::Write { path, content } => {
                write_file(&workspace.join(path), content.as_bytes());
            }
            SetupOp::WriteBinary { path, base64 } => {
                write_file(&workspace.join(path), &base64_decode(base64));
            }
            SetupOp::Remove { path } => {
                let _ = std::fs::remove_file(workspace.join(path));
            }
            SetupOp::Mkdir { path } => {
                let _ = std::fs::create_dir_all(workspace.join(path));
            }
            SetupOp::HomeWrite { path, content } => {
                write_file(&home.join(path), content.as_bytes());
            }
            SetupOp::SessionWrite { name, content } => {
                // 占位符替换必须保持 JSON 合法：统一用正斜杠（Node 的 path.resolve 与
                // Rust 的 js::resolve_path 都会归一）
                let text = content
                    .replace("<workspace>", &json_safe_path(workspace))
                    .replace("<root>", &json_safe_path(dir.parent().expect("根目录")));
                write_file(&sessions.join(name), text.as_bytes());
            }
            SetupOp::GitInit => {
                run_git(
                    workspace,
                    &["init".into(), "-q".into(), "-b".into(), "main".into()],
                );
                run_git(
                    workspace,
                    &[
                        "config".into(),
                        "user.name".into(),
                        "MeowCode Contract".into(),
                    ],
                );
                run_git(
                    workspace,
                    &[
                        "config".into(),
                        "user.email".into(),
                        "contract@example.invalid".into(),
                    ],
                );
                run_git(
                    workspace,
                    &["config".into(), "core.autocrlf".into(), "false".into()],
                );
                run_git(
                    workspace,
                    &["config".into(), "commit.gpgsign".into(), "false".into()],
                );
                run_git(
                    workspace,
                    &["config".into(), "core.fileMode".into(), "false".into()],
                );
                run_git(
                    workspace,
                    &["config".into(), "core.longpaths".into(), "true".into()],
                );
            }
            SetupOp::Git { args } => run_git(workspace, args),
            SetupOp::RemoteInit => {
                let remote = dir.join("remote.git");
                std::fs::create_dir_all(&remote).expect("创建远端目录");
                run_git(
                    dir,
                    &[
                        "init".into(),
                        "-q".into(),
                        "--bare".into(),
                        remote.to_string_lossy().into_owned(),
                    ],
                );
            }
            SetupOp::RemoteAdd { name } => {
                let remote = dir.join("remote.git");
                run_git(
                    workspace,
                    &[
                        "remote".into(),
                        "add".into(),
                        name.clone(),
                        remote.to_string_lossy().into_owned(),
                    ],
                );
            }
        }
    }
}

fn json_safe_path(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

// ---------------------------------------------------------------------------
// 注入的假实现
// ---------------------------------------------------------------------------

fn fake_web_search(spec: &FakeSpec) -> impl Fn(&str) -> Result<WebSearchResult, String> + '_ {
    move |_query: &str| {
        if spec.kind == "throw" {
            return Err(spec.message.clone().unwrap_or_default());
        }
        let value = spec.value.clone().unwrap_or(Value::Null);
        Ok(web_search_result_from(&value))
    }
}

fn fake_web_fetch(spec: &FakeSpec) -> impl Fn(&str) -> Result<WebFetchOutcome, String> + '_ {
    move |_url: &str| {
        if spec.kind == "throw" {
            return Err(spec.message.clone().unwrap_or_default());
        }
        let value = spec.value.clone().unwrap_or(Value::Null);
        Ok(WebFetchOutcome {
            output: value
                .get("output")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            url: value
                .get("url")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            status: value.get("status").and_then(Value::as_u64).unwrap_or(0) as u16,
            truncated: value
                .get("truncated")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        })
    }
}

fn web_search_result_from(value: &Value) -> WebSearchResult {
    let sources = value
        .get("sources")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .map(|item| WebSource {
                    url: item
                        .get("url")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                    title: item.get("title").and_then(Value::as_str).map(str::to_owned),
                    snippet: item
                        .get("snippet")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    summary: item
                        .get("summary")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    published_at: item
                        .get("publishedAt")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                })
                .collect()
        })
        .unwrap_or_default();
    let usage = value.get("usage").and_then(|usage| {
        let mapped = WebSearchUsage {
            input_tokens: usage.get("inputTokens").and_then(Value::as_f64),
            output_tokens: usage.get("outputTokens").and_then(Value::as_f64),
            cache_read_tokens: usage.get("cacheReadTokens").and_then(Value::as_f64),
            cache_write_tokens: usage.get("cacheWriteTokens").and_then(Value::as_f64),
        };
        mapped.to_value().map(|_| mapped)
    });
    WebSearchResult { sources, usage }
}

fn web_config_from(value: &Value) -> meow_tool_misc::web::WebConfig {
    meow_tool_misc::web::WebConfig {
        search_provider: value
            .get("searchProvider")
            .and_then(Value::as_str)
            .map(str::to_owned),
        fetch_provider: value
            .get("fetchProvider")
            .and_then(Value::as_str)
            .map(str::to_owned),
        send_original_question: value.get("sendOriginalQuestion").and_then(Value::as_bool),
        deepseek_api_key: value
            .get("deepseekApiKey")
            .and_then(Value::as_str)
            .map(str::to_owned),
    }
}

fn context_usage_from(value: &Value) -> ContextUsage {
    let breakdown = value.get("breakdown").cloned().unwrap_or(Value::Null);
    let detail = value
        .get("messageDetail")
        .and_then(Value::as_object)
        .map(|detail| ContextMessageDetail {
            tool_results: detail
                .get("toolResults")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .map(|item| {
                            (
                                item.get("name")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default()
                                    .to_owned(),
                                item.get("tokens").and_then(Value::as_f64).unwrap_or(0.0),
                            )
                        })
                        .collect()
                })
                .unwrap_or_default(),
            assistant_text: detail
                .get("assistantText")
                .and_then(Value::as_f64)
                .unwrap_or(0.0),
            user_text: detail
                .get("userText")
                .and_then(Value::as_f64)
                .unwrap_or(0.0),
            injected: detail
                .get("injected")
                .and_then(Value::as_f64)
                .unwrap_or(0.0),
            media: detail.get("media").and_then(Value::as_f64).unwrap_or(0.0),
            other: detail.get("other").and_then(Value::as_f64).unwrap_or(0.0),
        });
    ContextUsage {
        used_tokens: value
            .get("usedTokens")
            .and_then(Value::as_f64)
            .unwrap_or(0.0),
        context_window: value.get("contextWindow").and_then(Value::as_f64),
        source: value
            .get("source")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        breakdown: ContextBreakdown {
            system: breakdown
                .get("system")
                .and_then(Value::as_f64)
                .unwrap_or(0.0),
            tools: breakdown
                .get("tools")
                .and_then(Value::as_f64)
                .unwrap_or(0.0),
            skills: breakdown
                .get("skills")
                .and_then(Value::as_f64)
                .unwrap_or(0.0),
            messages: breakdown
                .get("messages")
                .and_then(Value::as_f64)
                .unwrap_or(0.0),
            other: breakdown
                .get("other")
                .and_then(Value::as_f64)
                .unwrap_or(0.0),
        },
        message_detail: detail,
        recommended_compaction: value
            .get("recommendedCompaction")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    }
}

fn context_state_from(value: Option<&Value>) -> ContextStatusState {
    let Some(value) = value else {
        return ContextStatusState::default();
    };
    ContextStatusState {
        has_active_turn: value
            .get("hasActiveTurn")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        compacting: value
            .get("compacting")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        has_uncompacted_messages: value
            .get("hasUncompactedMessages")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    }
}

// ---------------------------------------------------------------------------
// 回放
// ---------------------------------------------------------------------------

struct CasePaths {
    dir: PathBuf,
    workspace: PathBuf,
    home: PathBuf,
    sessions: PathBuf,
}

fn prepare_case(root: &Path, name: &str) -> CasePaths {
    let dir = root.join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("创建用例目录");
    let paths = CasePaths {
        workspace: dir.join("workspace"),
        home: dir.join("home"),
        sessions: dir.join("sessions"),
        dir,
    };
    std::fs::create_dir_all(&paths.workspace).expect("创建工作区");
    std::fs::create_dir_all(&paths.home).expect("创建 home");
    std::fs::create_dir_all(&paths.sessions).expect("创建会话目录");
    // user 层记忆走 os.homedir()；同时让 git 找不到宿主全局配置
    set_env("USERPROFILE", &paths.home.to_string_lossy());
    set_env("HOME", &paths.home.to_string_lossy());
    paths
}

/// 进程级环境：整个契约是一个测试函数，串行跑，不存在并发读写 `std::env` 的问题。
fn set_env(key: &str, value: &str) {
    // SAFETY: 调用方保证同一时刻没有其它线程在读 `std::env`（本文件只有一个 #[test]）。
    unsafe { std::env::set_var(key, value) };
}

fn run_tool_case(
    spec: &CaseSpec,
    paths: &CasePaths,
    big_file_bytes: usize,
    normalizer: &Normalizer,
) -> (Value, Value, Value) {
    // `workspaceOverride` 只影响传给 executeTool 的工作区字符串（`session.empty-workspace`
    // 用它模拟「这个会话没有工作区目录」），文件树仍然看真实的 workspace 目录。
    let workspace = match &spec.options.workspace_override {
        Some(text) => PathBuf::from(text),
        None => paths.workspace.clone(),
    };

    let session_search = spec
        .options
        .session_search
        .as_ref()
        .map(|options| SessionSearchOptions {
            sessions_dir: if options.missing_dir {
                paths.dir.join("no-such-sessions")
            } else {
                paths.sessions.clone()
            },
            exclude_session_id: options.exclude_session_id.clone(),
        });

    let web_search = spec.options.web_search.as_ref().map(fake_web_search);
    let web_fetch = spec.options.web_fetch.as_ref().map(fake_web_fetch);

    let mut ctx = ToolContext::new(&workspace, &paths.home);
    ctx.allow_outside_workspace = spec.options.allow_outside_workspace;
    ctx.session_search = session_search;
    ctx.web_search = web_search
        .as_ref()
        .map(|f| f as &dyn Fn(&str) -> Result<WebSearchResult, String>);
    ctx.web_fetch = web_fetch
        .as_ref()
        .map(|f| f as &dyn Fn(&str) -> Result<WebFetchOutcome, String>);

    let tool = spec.tool.as_deref().expect("tool 用例必须有 tool");
    let input = spec.input.clone().unwrap_or(Value::Null);
    let result = execute_tool(tool, &input, &ctx).unwrap_or_else(|| {
        panic!("{}：工具 {tool} 不在本批范围", spec.name);
    });

    let tree = snapshot_tree(&paths.workspace, &[".git"], big_file_bytes, normalizer);
    let session_tree = snapshot_tree(&paths.sessions, &[".search"], big_file_bytes, normalizer);
    (normalizer.value(&result.to_value()), tree, session_tree)
}

fn run_direct_case(
    spec: &CaseSpec,
    paths: &CasePaths,
    big_file_bytes: usize,
    normalizer: &Normalizer,
) -> (Value, Option<Value>) {
    match spec.kind.as_str() {
        "degrade" => {
            let tool = spec.tool.as_deref().unwrap_or("web_search");
            let output = spec.output.clone().unwrap_or_default();
            let degraded = degrade_structured_output(
                &paths.workspace,
                tool,
                &output,
                spec.spill_text.as_deref(),
            );
            let mut value = Map::new();
            value.insert("output".to_owned(), Value::String(degraded.output));
            value.insert("truncated".to_owned(), Value::Bool(degraded.truncated));
            value.insert(
                "spilled".to_owned(),
                degraded.spilled.map_or(Value::Null, Value::String),
            );
            let tree = snapshot_tree(&paths.workspace, &[".git"], big_file_bytes, normalizer);
            (normalizer.value(&Value::Object(value)), Some(tree))
        }
        "gitAction" => {
            let input = spec.input.clone().unwrap_or(Value::Null);
            let mut value = Map::new();
            value.insert(
                "action".to_owned(),
                Value::String(meow_tool_misc::git::git_action_of(&input)),
            );
            value.insert(
                "mutating".to_owned(),
                Value::Bool(meow_tool_misc::git::is_mutating_git_action(&input)),
            );
            value.insert(
                "forceApproval".to_owned(),
                Value::Bool(meow_tool_misc::git::is_force_approval_git_action(&input)),
            );
            (Value::Object(value), None)
        }
        "webFormat" => {
            let query = spec.query.clone().unwrap_or_default();
            let result = web_search_result_from(&spec.result.clone().unwrap_or(Value::Null));
            let text = format_web_search_result(
                &query,
                &result,
                spec.max_results
                    .unwrap_or(meow_tool_misc::web::WEB_SEARCH_MAX_RESULTS),
            );
            (normalizer.value(&Value::String(text)), None)
        }
        "webConfig" => {
            let current = web_config_from(&spec.current.clone().unwrap_or(Value::Null));
            let normalized = normalize_web_config(&current, spec.patch.as_ref());
            (normalized.to_value(), None)
        }
        "taskInput" => {
            let raw = spec.raw.clone();
            let (ok, error, rejection) = task_input_outcome(raw.as_deref());
            let mut value = Map::new();
            value.insert("ok".to_owned(), Value::Bool(ok));
            value.insert("error".to_owned(), error.map_or(Value::Null, Value::String));
            value.insert(
                "input".to_owned(),
                if ok {
                    meow_tool_misc::misc::validate_task_input(raw.as_deref())
                        .ok()
                        .unwrap_or(Value::Null)
                } else {
                    Value::Null
                },
            );
            value.insert(
                "rejection".to_owned(),
                rejection.map_or(Value::Null, Value::String),
            );
            (normalizer.value(&Value::Object(value)), None)
        }
        "contextStatus" => {
            let raw = spec.raw.clone();
            let validated = validate_context_status_input(raw.as_deref());
            let mut value = Map::new();
            match validated {
                Err(error) => {
                    value.insert("ok".to_owned(), Value::Bool(false));
                    value.insert("error".to_owned(), Value::String(error));
                    value.insert("output".to_owned(), Value::Null);
                }
                Ok(input) => {
                    let usage = context_usage_from(&spec.usage.clone().unwrap_or(Value::Null));
                    let state = context_state_from(spec.state.as_ref());
                    value.insert("ok".to_owned(), Value::Bool(true));
                    value.insert("error".to_owned(), Value::Null);
                    value.insert(
                        "output".to_owned(),
                        Value::String(context_status_output_for(&input, &usage, state)),
                    );
                }
            }
            (normalizer.value(&Value::Object(value)), None)
        }
        "askUser" => {
            let input = spec.input.clone().unwrap_or(Value::Null);
            let answers = spec.answers.clone().unwrap_or_default();
            let (questions, output) = ask_user_tool(&input, &answers);
            let mut value = Map::new();
            value.insert("questions".to_owned(), Value::Array(questions));
            value.insert("output".to_owned(), Value::String(output));
            (normalizer.value(&Value::Object(value)), None)
        }
        "diagnostics" => {
            let input = spec.input.clone().unwrap_or(Value::Null);
            let allow_outside = spec.allow_outside_workspace.unwrap_or(false);
            let request: DiagnosticsRequest = diagnostics_request(&input, allow_outside);
            // `nodeResult` 是 Node 真跑 LSP 的旁证，本批不实现：契约只钉 executeTool
            // 转发出去的入参形状，所以这里只把 `request` 交给比对。
            let mut value = Map::new();
            value.insert("request".to_owned(), request.to_value());
            (Value::Object(value), None)
        }
        other => panic!("{}：未知的用例类型 {other}", spec.name),
    }
}

#[test]
fn tool_misc_matches_node_recordings() {
    let cases_file: CasesFile = serde_json::from_str(
        &std::fs::read_to_string(Path::new(FIXTURES).join("cases.json"))
            .expect("fixtures/tool-misc/cases.json 缺失：先跑 record"),
    )
    .expect("cases.json 必须能解析");
    let expected_file: ExpectedFile = serde_json::from_str(
        &std::fs::read_to_string(Path::new(FIXTURES).join("expected.json"))
            .expect("fixtures/tool-misc/expected.json 缺失：先跑 record"),
    )
    .expect("expected.json 必须能解析");

    assert_eq!(
        cases_file.cases.len(),
        expected_file.cases.len(),
        "cases.json 与 expected.json 的用例数不一致：重新录制"
    );

    let root = std::env::temp_dir().join("meow-tool-misc-contract");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("创建根目录");
    std::fs::write(root.join("no-global-config"), "").expect("创建空全局配置");
    let normalizer = Normalizer::new(&root);

    // git 确定性：固定 author/committer 与日期，挡掉宿主配置
    for (key, value) in [
        ("GIT_AUTHOR_NAME", "MeowCode Contract"),
        ("GIT_AUTHOR_EMAIL", "contract@example.invalid"),
        ("GIT_COMMITTER_NAME", "MeowCode Contract"),
        ("GIT_COMMITTER_EMAIL", "contract@example.invalid"),
        ("GIT_AUTHOR_DATE", "2026-01-01T00:00:00+00:00"),
        ("GIT_COMMITTER_DATE", "2026-01-01T00:00:00+00:00"),
        ("GIT_CONFIG_NOSYSTEM", "1"),
        (
            "GIT_CONFIG_GLOBAL",
            root.join("no-global-config").to_string_lossy().as_ref(),
        ),
    ] {
        set_env(key, value);
    }

    let mut by_name: BTreeMap<&str, &ExpectedCase> = BTreeMap::new();
    for case in &expected_file.cases {
        by_name.insert(case.name.as_str(), case);
    }

    let mut failures: Vec<String> = Vec::new();
    for spec in &cases_file.cases {
        let Some(expected) = by_name.get(spec.name.as_str()) else {
            failures.push(format!("{}：expected.json 里没有这个用例", spec.name));
            continue;
        };
        let paths = prepare_case(&root, &spec.name);
        apply_setup(
            &paths.dir,
            &paths.workspace,
            &paths.home,
            &paths.sessions,
            &spec.setup,
        );

        if spec.kind == "tool" {
            let (result, tree, session_tree) =
                run_tool_case(spec, &paths, cases_file.big_file_bytes, &normalizer);
            if let Some(expected_result) = &expected.result {
                push_diff(
                    &mut failures,
                    &format!("{} · result", spec.name),
                    expected_result,
                    &result,
                );
            }
            if let Some(expected_tree) = &expected.tree {
                push_diff(
                    &mut failures,
                    &format!("{} · tree", spec.name),
                    expected_tree,
                    &tree,
                );
            }
            if let Some(expected_sessions) = &expected.session_tree {
                push_diff(
                    &mut failures,
                    &format!("{} · sessionTree", spec.name),
                    expected_sessions,
                    &session_tree,
                );
            }
        } else {
            let (value, tree) =
                run_direct_case(spec, &paths, cases_file.big_file_bytes, &normalizer);
            if let Some(expected_value) = &expected.value {
                // diagnostics 的 `nodeResult` 是 Node 真跑 LSP 的旁证，本批不实现，只比 `request`
                let (expected_value, actual_value) = if spec.kind == "diagnostics" {
                    (
                        expected_value.get("request").unwrap_or(expected_value),
                        value.get("request").unwrap_or(&value),
                    )
                } else {
                    (expected_value, &value)
                };
                push_diff(
                    &mut failures,
                    &format!("{} · value", spec.name),
                    expected_value,
                    actual_value,
                );
            }
            if let (Some(expected_tree), Some(tree)) = (&expected.tree, &tree) {
                push_diff(
                    &mut failures,
                    &format!("{} · tree", spec.name),
                    expected_tree,
                    tree,
                );
            }
        }

        let _ = std::fs::remove_dir_all(&paths.dir);
    }

    let _ = std::fs::remove_dir_all(&root);

    assert!(
        failures.is_empty(),
        "{} 个用例与 Node 录制不一致（前 10 条）：\n\n{}",
        failures.len(),
        failures
            .iter()
            .take(10)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n\n")
    );
}

/// `formatToolRejection` 的 `availableTools` 分支没有 Node 侧的直接录制（task 的拒绝
/// 文案从不带可用工具列表），这里补一条单测把形状钉住。
#[test]
fn rejection_text_matches_the_documented_shape() {
    let text = format_tool_rejection(
        "task",
        RejectionKind::InvalidArguments,
        "missing required string argument \"description\" (required: description).",
        Some("{}"),
        None,
        None,
    );
    assert_eq!(
        text,
        "Tool call rejected (invalid_arguments).\nTool: task\nReason: missing required string argument \"description\" (required: description).\nArguments received: {}\nFix: send one JSON object with double-quoted keys, no trailing commas, and every required field present; then call task again."
    );
}

/// `web_search` / `web_fetch` 的「不可用」与「注入抛错」两条路径：
/// 前者是 `{ ok, output }`，后者走 executeTool 的最外层 catch `{ output, ok }`。
#[test]
fn unavailable_and_throwing_injections_use_different_key_orders() {
    let dir = std::env::temp_dir().join("meow-misc-order");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let unavailable = web_search_tool(&serde_json::json!({ "query": "x" }), &dir, None);
    assert_eq!(
        serde_json::to_string(&unavailable.to_value()).unwrap(),
        r#"{"ok":false,"output":"Web search is not available for the current model."}"#
    );

    let boom: &dyn Fn(&str) -> Result<WebSearchResult, String> =
        &|_| Err("provider exploded".to_owned());
    let thrown = web_search_tool(&serde_json::json!({ "query": "x" }), &dir, Some(boom));
    assert_eq!(
        serde_json::to_string(&thrown.to_value()).unwrap(),
        r#"{"output":"provider exploded","ok":false}"#
    );

    let missing = web_fetch_tool(&serde_json::json!({}), &dir, None);
    assert_eq!(
        serde_json::to_string(&missing.to_value()).unwrap(),
        r#"{"ok":false,"output":"web_fetch requires a non-empty \"url\"."}"#
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// `run_session_search_tool` 在没有注入点时的文案（executeTool 之外唯一能直接验的一条）。
#[test]
fn session_search_without_injection_reports_unavailable() {
    let result = run_session_search_tool(&serde_json::json!({ "query": "x" }), "/tmp", None);
    assert!(!result.ok);
    assert_eq!(
        result.output,
        "Session search is not available in this runtime."
    );
}
