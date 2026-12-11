//! glob / grep 的 ripgrep 子进程（对齐 `src/agent/search.ts`）。
//!
//! 三个必须照搬的细节：
//! - **逐行**消费 rg 的 `--json` 事件：chunk 边界不等于行边界，
//!   逐 chunk split + JSON.parse 会把跨 chunk 的事件切成两段非法 JSON 后静默丢掉结果；
//! - **收满 limit 立刻终止 rg**：否则 rg 会把整个工作区扫完才退出；
//! - **落盘存裁剪前的全文**（`spillText`）：否则模型按提示去读 artifact 却读不到裁剪后的内容，
//!   只能重跑整次搜索——那是一次完整上下文重发。

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use meow_context::tool_budget::truncate_to_tokens;
use meow_store::js::trim_js;
use serde_json::Value;

use crate::collate::sort_base_sensitive;
use crate::jsutil::{
    node_extname, number_or, number_to_string, or_fallback, slice_head, utf16_len,
};
use crate::paths::{display_path, resolve_tool_path};
use crate::result::ToolResult;
use crate::text::strip_trailing_newline;

/// 内联文本的 token 上限；完整 body 通过 `spillText` 交回调用方。
pub const MAX_SEARCH_TOKENS: f64 = 2_000.0;
pub const SEARCH_TIMEOUT_MS: u64 = 30_000;
pub const DEFAULT_GLOB_RESULTS: f64 = 100.0;
pub const DEFAULT_GREP_RESULTS: f64 = 100.0;
pub const MAX_SEARCH_RESULTS: f64 = 500.0;
pub const MAX_CONTEXT_LINES: f64 = 10.0;
/// 单条匹配行的展示上限：minified 文件一行可达几十万字符，会把整次搜索预算吃光。
pub const MAX_GREP_LINE_CHARS: usize = 500;
/// 快速打开（Ctrl+P）一次列出的文件数上限。
pub const MAX_LISTED_FILES: usize = 3_000;

/// 搜索时忽略的目录（构建产物 / 依赖 / VCS 内部）。
pub const IGNORED_GLOBS: [&str; 15] = [
    ".git/**",
    ".hg/**",
    ".svn/**",
    ".meowcode/**",
    "node_modules/**",
    "dist/**",
    "build/**",
    "out/**",
    ".venv/**",
    "venv/**",
    "__pycache__/**",
    "target/**",
    ".next/**",
    ".turbo/**",
    ".cache/**",
];

/// 结构化 grep 的单条结果（code mode 沙箱用）。
#[derive(Debug, Clone, PartialEq)]
pub struct GrepMatch {
    pub path: String,
    pub line: f64,
    pub text: String,
}

/// rg 一次运行的收尾状态。
#[derive(Debug, Clone, Default)]
pub struct RipgrepRun {
    pub code: Option<i32>,
    pub stderr: String,
    pub stdout: String,
    pub timed_out: bool,
    /// 消费者提前收够结果并终止了 rg：此时退出码不是 0/1，但不能当失败
    pub stopped_early: bool,
}

fn binary_name() -> &'static str {
    if cfg!(windows) { "rg.exe" } else { "rg" }
}

/// `resolveRipgrepPath`。
///
/// 与 Node 的唯一差异在最后一步：Node 会 `import("@vscode/ripgrep")` 拿内置二进制，
/// Rust 进程没有 npm 模块，改成按同名可执行文件在 `PATH` 上找；找不到时抛同一句提示。
pub fn resolve_ripgrep_path() -> Result<PathBuf, String> {
    if let Ok(configured) = std::env::var("MEOWCODE_RIPGREP_PATH") {
        let trimmed = trim_js(&configured);
        if !trimmed.is_empty() {
            return Ok(PathBuf::from(trimmed));
        }
    }
    if let Ok(resources) = std::env::var("MEOWCODE_RESOURCES_PATH") {
        let trimmed = trim_js(&resources);
        if !trimmed.is_empty() {
            return Ok(Path::new(trimmed)
                .join("agent-server")
                .join("ripgrep")
                .join(binary_name()));
        }
    }
    if let Some(found) = find_on_path(binary_name()) {
        return Ok(found);
    }
    Err(
        "Built-in ripgrep is not available. Set MEOWCODE_RIPGREP_PATH to the rg executable."
            .to_owned(),
    )
}

fn find_on_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for directory in std::env::split_paths(&path) {
        let candidate = directory.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn ignored_glob_args() -> Vec<String> {
    IGNORED_GLOBS
        .iter()
        .flat_map(|glob| ["--glob".to_owned(), format!("!{glob}")])
        .collect()
}

/// `normalizeResults`：非有限值 / 小于 1 回退到默认值，其余向下取整并夹到 500。
pub fn normalize_results(value: Option<&Value>, fallback: f64) -> f64 {
    let parsed = number_or(value, fallback);
    if !parsed.is_finite() || parsed < 1.0 {
        return fallback;
    }
    parsed.floor().min(MAX_SEARCH_RESULTS)
}

/// `clipMatchLine`。
fn clip_match_line(text: &str) -> String {
    let length = utf16_len(text);
    if length <= MAX_GREP_LINE_CHARS {
        return text.to_owned();
    }
    format!(
        "{}…[+{} chars]",
        slice_head(text, MAX_GREP_LINE_CHARS),
        number_to_string((length - MAX_GREP_LINE_CHARS) as f64)
    )
}

/// `truncateSearchOutput`：内联裁到 2k tokens，完整 body 走 `spillText`。
fn truncate_search_output(text: &str) -> (String, Option<String>) {
    let truncated = truncate_to_tokens(text, MAX_SEARCH_TOKENS, None, None);
    if !truncated.truncated {
        (text.to_owned(), None)
    } else {
        (truncated.text, Some(text.to_owned()))
    }
}

/// 搜索根：先用 realpath 做越界校验，再返回工作区内相对路径（越界模式则返回绝对路径）。
///
/// rg 的 cwd 是 workspace：传工作区内相对路径可避免 8.3 短路径、junction 或 macOS
/// `/var -> /private/var` 符号链接导致 rg `getcwd()` 与绝对路径不匹配、使 `--glob` 忽略规则失效。
pub fn search_root(
    workspace: &Path,
    target: &str,
    allow_outside_workspace: bool,
    extra_roots: &[String],
) -> Result<String, String> {
    // 校验结果本身被丢弃——Node 也只是拿它做越界闸门
    resolve_tool_path(workspace, target, allow_outside_workspace, extra_roots)?;
    let absolute = crate::paths::resolve_absolute(&workspace.join(target));
    let relative =
        crate::paths::path_relative(&crate::paths::resolve_absolute(workspace), &absolute);
    if relative.is_empty() {
        return Ok(".".to_owned());
    }
    if !relative.starts_with("..") && !Path::new(&relative).is_absolute() {
        return Ok(relative);
    }
    Ok(absolute.to_string_lossy().into_owned())
}

/// `spawnRipgrep`：`on_line` 返回 false 表示结果已收够，立刻终止 rg 并停止缓冲。
pub fn spawn_ripgrep(
    executable: &Path,
    args: &[String],
    workspace: &Path,
    mut on_line: Option<&mut dyn FnMut(&str) -> bool>,
) -> std::io::Result<RipgrepRun> {
    let mut child = Command::new(executable)
        .args(args)
        .current_dir(workspace)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;

    let mut stdout = child.stdout.take().expect("stdout 已管道化");
    let mut stderr = child.stderr.take().expect("stderr 已管道化");

    let (out_tx, out_rx) = mpsc::channel::<Vec<u8>>();
    let out_thread = std::thread::spawn(move || {
        let mut buffer = [0u8; 65_536];
        loop {
            match stdout.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(count) => {
                    if out_tx.send(buffer[..count].to_vec()).is_err() {
                        break;
                    }
                }
            }
        }
    });

    // stderr 用 `chunk.toString("utf8")` 逐块累加（Node 也没用 StringDecoder）
    let stderr_buffer = Arc::new(Mutex::new(String::new()));
    let stderr_sink = stderr_buffer.clone();
    let err_thread = std::thread::spawn(move || {
        let mut buffer = [0u8; 8_192];
        loop {
            match stderr.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(count) => {
                    if let Ok(mut sink) = stderr_sink.lock() {
                        sink.push_str(&String::from_utf8_lossy(&buffer[..count]));
                    }
                }
            }
        }
    });

    let deadline = Instant::now() + Duration::from_millis(SEARCH_TIMEOUT_MS);
    let mut pending: Vec<u8> = Vec::new();
    let mut stdout_text = String::new();
    let mut stopped_early = false;
    let mut timed_out = false;

    loop {
        let now = Instant::now();
        if now >= deadline {
            timed_out = true;
            let _ = child.kill();
            break;
        }
        match out_rx.recv_timeout(deadline - now) {
            Ok(chunk) => {
                if on_line.is_none() {
                    stdout_text.push_str(&String::from_utf8_lossy(&chunk));
                    continue;
                }
                pending.extend_from_slice(&chunk);
                let mut start = 0usize;
                let mut stop = false;
                while let Some(offset) = pending[start..].iter().position(|byte| *byte == b'\n') {
                    let end = start + offset;
                    let line_end = if end > start && pending[end - 1] == b'\r' {
                        end - 1
                    } else {
                        end
                    };
                    let line = String::from_utf8_lossy(&pending[start..line_end]).into_owned();
                    start = end + 1;
                    if line.is_empty() {
                        continue;
                    }
                    let keep_going = on_line.as_mut().is_none_or(|callback| callback(&line));
                    if !keep_going {
                        stop = true;
                        break;
                    }
                }
                pending.drain(..start);
                if stop {
                    stopped_early = true;
                    let _ = child.kill();
                    break;
                }
            }
            Err(RecvTimeoutError::Timeout) => {
                timed_out = true;
                let _ = child.kill();
                break;
            }
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }

    let status = child.wait().ok();
    drop(out_rx);
    let _ = out_thread.join();
    let _ = err_thread.join();

    // close 回调：onLine 存在且没提前收够时，尾部残留也要当一行送出去
    let tail = String::from_utf8_lossy(&pending).into_owned();
    if on_line.is_some() && !stopped_early {
        if !tail.is_empty() {
            let keep_going = on_line.as_mut().is_none_or(|callback| callback(&tail));
            if !keep_going {
                stopped_early = true;
            }
        }
    } else {
        stdout_text.push_str(&tail);
    }

    Ok(RipgrepRun {
        code: status.and_then(|status| status.code()),
        stderr: stderr_buffer
            .lock()
            .map(|value| value.clone())
            .unwrap_or_default(),
        stdout: stdout_text,
        timed_out,
        stopped_early,
    })
}

fn glob_args(pattern: &str, absolute_target: &str) -> Vec<String> {
    let mut args = vec![
        "--files".to_owned(),
        "--no-messages".to_owned(),
        "--color=never".to_owned(),
        "--no-require-git".to_owned(),
    ];
    args.extend(ignored_glob_args());
    args.push("--glob".to_owned());
    args.push(pattern.to_owned());
    args.push("--".to_owned());
    args.push(absolute_target.to_owned());
    args
}

/// rg 的 stdout 按 `/\r?\n/` 切开、去掉空行。
fn stdout_lines(stdout: &str) -> Vec<&str> {
    stdout
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .filter(|line| !line.is_empty())
        .collect()
}

fn ripgrep_failure(run: &RipgrepRun, fallback: &str) -> ToolResult {
    let stderr = trim_js(&run.stderr);
    let output = if stderr.is_empty() {
        fallback.to_owned()
    } else {
        stderr.to_owned()
    };
    ToolResult::output_ok(output, false)
}

/// `searchGlob`。
pub fn search_glob(
    workspace: &Path,
    target: &str,
    pattern: &str,
    max_results: Option<&Value>,
    allow_outside_workspace: bool,
    extra_roots: &[String],
) -> Result<ToolResult, String> {
    let normalized_pattern = trim_js(pattern);
    if normalized_pattern.is_empty() {
        return Ok(ToolResult::output_ok("pattern must not be empty.", false));
    }
    let absolute_target = search_root(workspace, target, allow_outside_workspace, extra_roots)?;
    let limit = normalize_results(max_results, DEFAULT_GLOB_RESULTS);
    let executable = resolve_ripgrep_path()?;
    let run = spawn_ripgrep(
        &executable,
        &glob_args(normalized_pattern, &absolute_target),
        workspace,
        None,
    )
    .map_err(|error| error.to_string())?;

    if run.timed_out {
        return Ok(ToolResult::output_ok("File search timed out.", false));
    }
    if run.code != Some(0) && run.code != Some(1) {
        return Ok(ripgrep_failure(&run, "ripgrep failed."));
    }

    let mut all_files: Vec<String> = stdout_lines(&run.stdout)
        .into_iter()
        .map(|line| display_path(workspace, Path::new(line)))
        .collect();
    sort_base_sensitive(&mut all_files);
    let limit_index = (limit as usize).min(all_files.len());
    let files = &all_files[..limit_index];
    let body = if files.is_empty() {
        "(no matching files)".to_owned()
    } else {
        files.join("\n")
    };
    let limit_notice = if all_files.len() as f64 > limit {
        format!(
            "\n... [truncated: showing first {} of {} paths; narrow the pattern or raise maxResults (max {})]",
            number_to_string(limit),
            all_files.len(),
            number_to_string(MAX_SEARCH_RESULTS)
        )
    } else {
        String::new()
    };
    let (inline, spill_text) = truncate_search_output(&body);
    let mut result = ToolResult::output_ok(format!("{inline}{limit_notice}"), true);
    if let Some(spill) = spill_text {
        result.set("spillText", Value::String(format!("{spill}{limit_notice}")));
    }
    Ok(result)
}

/// `searchGrep` 的可选项。
#[derive(Debug, Default, Clone)]
pub struct GrepOptions<'a> {
    pub fixed: Option<&'a Value>,
    pub case_sensitive: Option<&'a Value>,
    pub context_lines: Option<&'a Value>,
    pub max_results: Option<&'a Value>,
}

/// `searchGrep`。
pub fn search_grep(
    workspace: &Path,
    target: &str,
    pattern: &str,
    options: &GrepOptions<'_>,
    allow_outside_workspace: bool,
    extra_roots: &[String],
) -> Result<ToolResult, String> {
    let normalized_pattern = pattern.to_owned();
    if normalized_pattern.is_empty() {
        return Ok(ToolResult::output_ok("pattern must not be empty.", false));
    }
    let absolute_target = search_root(workspace, target, allow_outside_workspace, extra_roots)?;
    let limit = normalize_results(options.max_results, DEFAULT_GREP_RESULTS);
    // `Math.min(Math.max(Number(x ?? 0) || 0, 0), MAX_CONTEXT_LINES)`：
    // `|| 0` 已经把 NaN 归零，所以 clamp 不会碰到 NaN
    let context_lines =
        or_fallback(number_or(options.context_lines, 0.0), 0.0).clamp(0.0, MAX_CONTEXT_LINES);

    let mut args = vec![
        "--json".to_owned(),
        "--no-messages".to_owned(),
        "--color=never".to_owned(),
        "--no-require-git".to_owned(),
    ];
    args.extend(ignored_glob_args());
    // Node 用的是 `=== false` / `=== true` 严格比较：只有真正的布尔值才生效
    if options.case_sensitive == Some(&Value::Bool(false)) {
        args.push("--ignore-case".to_owned());
    }
    if options.fixed == Some(&Value::Bool(true)) {
        args.push("--fixed-strings".to_owned());
    }
    if context_lines > 0.0 {
        args.push("--context".to_owned());
        args.push(number_to_string(context_lines));
    }
    args.push("--".to_owned());
    args.push(normalized_pattern.to_owned());
    args.push(absolute_target);

    let executable = resolve_ripgrep_path()?;
    let mut lines: Vec<String> = Vec::new();
    let mut matches = 0usize;
    {
        let mut on_line = |line: &str| -> bool {
            let Ok(event) = serde_json::from_str::<Value>(line) else {
                return true;
            };
            let data = event.get("data");
            let raw_text = data
                .and_then(|data| data.get("lines"))
                .and_then(|lines| lines.get("text"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let text = clip_match_line(strip_trailing_newline(raw_text));
            let relative_path = data
                .and_then(|data| data.get("path"))
                .and_then(|path| path.get("text"))
                .and_then(Value::as_str)
                .map(|path| display_path(workspace, Path::new(path)))
                .unwrap_or_default();
            let line_number = data
                .and_then(|data| data.get("line_number"))
                .map_or(0.0, meow_context::js::to_number);
            let kind = event.get("type").and_then(Value::as_str).unwrap_or("");
            if kind == "match" && !relative_path.is_empty() {
                matches += 1;
                lines.push(format!(
                    "{relative_path}:{}: {text}",
                    number_to_string(line_number)
                ));
                // 收够就终止 rg：否则 rg 会把整个工作区扫完才退出
                if matches as f64 >= limit {
                    return false;
                }
            } else if kind == "context" && !relative_path.is_empty() {
                lines.push(format!(
                    "{relative_path}:{}: {text}",
                    number_to_string(line_number)
                ));
            }
            true
        };
        let run = spawn_ripgrep(&executable, &args, workspace, Some(&mut on_line))
            .map_err(|error| error.to_string())?;

        if run.timed_out {
            return Ok(ToolResult::output_ok("Content search timed out.", false));
        }
        if run.code != Some(0) && run.code != Some(1) && !run.stopped_early {
            return Ok(ripgrep_failure(&run, "ripgrep failed."));
        }
    }

    let body = if lines.is_empty() {
        "(no matches)".to_owned()
    } else {
        lines.join("\n")
    };
    let limit_notice = if matches as f64 >= limit {
        format!(
            "\n... [truncated: showing first {matches} matches; narrow the pattern or raise maxResults (max {})]",
            number_to_string(MAX_SEARCH_RESULTS)
        )
    } else {
        String::new()
    };
    let (inline, spill_text) = truncate_search_output(&body);
    let mut result = ToolResult::output_ok(format!("{inline}{limit_notice}"), true);
    if let Some(spill) = spill_text {
        result.set("spillText", Value::String(format!("{spill}{limit_notice}")));
    }
    Ok(result)
}

/// `globPaths`：结构化 glob（code mode 沙箱用），返回工作区相对路径数组。
pub fn glob_paths(
    workspace: &Path,
    target: &str,
    pattern: &str,
    max_results: Option<&Value>,
    allow_outside_workspace: bool,
) -> Result<Vec<String>, String> {
    let normalized_pattern = trim_js(pattern);
    if normalized_pattern.is_empty() {
        return Ok(Vec::new());
    }
    let absolute_target = search_root(workspace, target, allow_outside_workspace, &[])?;
    let limit = normalize_results(max_results, DEFAULT_GLOB_RESULTS);
    let executable = resolve_ripgrep_path()?;
    let run = spawn_ripgrep(
        &executable,
        &glob_args(normalized_pattern, &absolute_target),
        workspace,
        None,
    )
    .map_err(|error| error.to_string())?;
    if run.timed_out {
        return Err("File search timed out.".to_owned());
    }
    if run.code != Some(0) && run.code != Some(1) {
        return Err({
            let stderr = trim_js(&run.stderr);
            if stderr.is_empty() {
                "ripgrep failed.".to_owned()
            } else {
                stderr.to_owned()
            }
        });
    }
    let mut files: Vec<String> = stdout_lines(&run.stdout)
        .into_iter()
        .map(|line| display_path(workspace, Path::new(line)))
        .collect();
    sort_base_sensitive(&mut files);
    files.truncate(limit as usize);
    Ok(files)
}

/// `grepMatches`：结构化 grep，只含 match 事件，不含 context 行。
pub fn grep_matches(
    workspace: &Path,
    target: &str,
    pattern: &str,
    fixed: bool,
    case_sensitive: bool,
    max_results: Option<&Value>,
    allow_outside_workspace: bool,
) -> Result<Vec<GrepMatch>, String> {
    let normalized_pattern = trim_js(pattern);
    if normalized_pattern.is_empty() {
        return Ok(Vec::new());
    }
    let absolute_target = search_root(workspace, target, allow_outside_workspace, &[])?;
    let limit = normalize_results(max_results, DEFAULT_GREP_RESULTS);
    let mut args = vec![
        "--json".to_owned(),
        "--no-messages".to_owned(),
        "--color=never".to_owned(),
        "--no-require-git".to_owned(),
    ];
    args.extend(ignored_glob_args());
    if !case_sensitive {
        args.push("--ignore-case".to_owned());
    }
    if fixed {
        args.push("--fixed-strings".to_owned());
    }
    args.push("--".to_owned());
    args.push(normalized_pattern.to_owned());
    args.push(absolute_target);

    let executable = resolve_ripgrep_path()?;
    let mut matches: Vec<GrepMatch> = Vec::new();
    {
        let mut on_line = |line: &str| -> bool {
            let Ok(event) = serde_json::from_str::<Value>(line) else {
                return true;
            };
            let data = event.get("data");
            let relative_path = data
                .and_then(|data| data.get("path"))
                .and_then(|path| path.get("text"))
                .and_then(Value::as_str)
                .map(|path| display_path(workspace, Path::new(path)))
                .unwrap_or_default();
            if event.get("type").and_then(Value::as_str) != Some("match")
                || relative_path.is_empty()
            {
                return true;
            }
            let line_number = data
                .and_then(|data| data.get("line_number"))
                .map_or(0.0, meow_context::js::to_number);
            let text = data
                .and_then(|data| data.get("lines"))
                .and_then(|lines| lines.get("text"))
                .and_then(Value::as_str)
                .map(strip_trailing_newline)
                .unwrap_or("")
                .to_owned();
            matches.push(GrepMatch {
                path: relative_path,
                line: line_number,
                text,
            });
            matches.len() as f64 >= limit
        };
        let run = spawn_ripgrep(&executable, &args, workspace, Some(&mut on_line))
            .map_err(|error| error.to_string())?;
        if run.timed_out {
            return Err("Content search timed out.".to_owned());
        }
        if run.code != Some(0) && run.code != Some(1) && !run.stopped_early {
            return Err({
                let stderr = trim_js(&run.stderr);
                if stderr.is_empty() {
                    "ripgrep failed.".to_owned()
                } else {
                    stderr.to_owned()
                }
            });
        }
    }
    Ok(matches)
}

/// `listWorkspaceFiles`：快速打开（Ctrl+P）用，一次列出工作区文件。
pub fn list_workspace_files(workspace: &Path) -> Result<Vec<String>, String> {
    let executable = resolve_ripgrep_path()?;
    let mut args = vec![
        "--files".to_owned(),
        "--no-messages".to_owned(),
        "--color=never".to_owned(),
        "--no-require-git".to_owned(),
    ];
    args.extend(ignored_glob_args());
    args.push("--".to_owned());
    args.push(".".to_owned());
    let run =
        spawn_ripgrep(&executable, &args, workspace, None).map_err(|error| error.to_string())?;
    if run.timed_out {
        return Err("File listing timed out.".to_owned());
    }
    if run.code != Some(0) && run.code != Some(1) {
        return Err({
            let stderr = trim_js(&run.stderr);
            if stderr.is_empty() {
                "ripgrep failed.".to_owned()
            } else {
                stderr.to_owned()
            }
        });
    }
    let mut files: Vec<String> = stdout_lines(&run.stdout)
        .into_iter()
        // 统一 / 分隔：客户端（快开 / 文件页签）按 posix 路径处理
        .map(|line| display_path(workspace, Path::new(line)).replace('\\', "/"))
        .collect();
    sort_base_sensitive(&mut files);
    files.truncate(MAX_LISTED_FILES);
    Ok(files)
}

/// 扩展名判定的小工具（供调用方判断是否走图片通道）。
pub fn extension_of(path: &str) -> String {
    node_extname(path).to_lowercase()
}
