//! 结构化 grep / glob（对齐 `src/agent/search.ts` 的 `grepMatches` / `globPaths`）。
//!
//! `run_code` 的只读桥直接用它们：结果进沙箱内存与执行日志，不进模型上下文。
//! 参数与忽略规则与 `searchGrep` / `searchGlob` 完全同一套，改一处就等于改两处。

use std::io::{BufRead, BufReader, Read};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use meow_context::js::to_number;
use serde_json::Value;

const SEARCH_TIMEOUT_MS: u64 = 30_000;
const DEFAULT_GLOB_RESULTS: f64 = 100.0;
const DEFAULT_GREP_RESULTS: f64 = 100.0;
const MAX_SEARCH_RESULTS: f64 = 500.0;

const IGNORED_GLOBS: &[&str] = &[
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

fn ignored_glob_args() -> Vec<String> {
    IGNORED_GLOBS
        .iter()
        .flat_map(|glob| ["--glob".to_string(), format!("!{glob}")])
        .collect()
}

/// `normalizeResults(value, fallback)`
fn normalize_results(value: Option<&Value>, fallback: f64) -> usize {
    let parsed = to_number(value.unwrap_or(&Value::Null));
    let parsed = if value.is_none() || parsed.is_nan() {
        fallback
    } else {
        parsed
    };
    if !parsed.is_finite() || parsed < 1.0 {
        return fallback as usize;
    }
    parsed.floor().min(MAX_SEARCH_RESULTS) as usize
}

/// `resolveRipgrepPath()`
pub fn resolve_ripgrep_path() -> Result<String, String> {
    let process = crate::env::process_env();
    if let Some(configured) = process.get("MEOWCODE_RIPGREP_PATH").and_then(Value::as_str) {
        let trimmed = configured.trim();
        if !trimmed.is_empty() {
            return Ok(trimmed.to_string());
        }
    }
    if let Some(resources) = process
        .get("MEOWCODE_RESOURCES_PATH")
        .and_then(Value::as_str)
    {
        let trimmed = resources.trim();
        if !trimmed.is_empty() {
            return Ok(Path::new(trimmed)
                .join("agent-server")
                .join("ripgrep")
                .join(binary_name())
                .to_string_lossy()
                .to_string());
        }
    }
    Err(
        "Built-in ripgrep is not available. Set MEOWCODE_RIPGREP_PATH to the rg executable."
            .to_string(),
    )
}

fn binary_name() -> &'static str {
    if cfg!(windows) { "rg.exe" } else { "rg" }
}

fn resolve_lexical(path: &Path) -> PathBuf {
    let base = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(path)
    };
    let mut out = PathBuf::new();
    for component in base.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// `canonicalPathSync(value)`：尾部尚不存在的路径向上找到最近存在的祖先再拼回去。
fn canonical_path(value: &Path) -> PathBuf {
    let resolved = resolve_lexical(value);
    let mut missing: Vec<std::ffi::OsString> = Vec::new();
    let mut current = resolved.clone();
    loop {
        match std::fs::canonicalize(&current) {
            Ok(real) => {
                let mut out = real;
                for segment in missing.iter().rev() {
                    out.push(segment);
                }
                return out;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let Some(parent) = current.parent().map(Path::to_path_buf) else {
                    return resolved;
                };
                if parent == current {
                    return resolved;
                }
                let Some(name) = current.file_name() else {
                    return resolved;
                };
                missing.push(name.to_os_string());
                current = parent;
            }
            Err(_) => return resolved,
        }
    }
}

fn contains_lexically(base: &Path, target: &Path) -> bool {
    match relative(base, target) {
        Some(relative) => relative.is_empty() || !relative.starts_with(".."),
        None => false,
    }
}

/// `path.relative(base, target)`；不在同一根下返回 `None`（Node 的 `path.isAbsolute` 分支）。
fn relative(base: &Path, target: &Path) -> Option<String> {
    let base_parts: Vec<String> = base
        .components()
        .map(|component| component.as_os_str().to_string_lossy().into_owned())
        .collect();
    let target_parts: Vec<String> = target
        .components()
        .map(|component| component.as_os_str().to_string_lossy().into_owned())
        .collect();
    let same = |left: &str, right: &str| {
        if cfg!(windows) {
            left.eq_ignore_ascii_case(right)
        } else {
            left == right
        }
    };
    let mut common = 0;
    while common < base_parts.len()
        && common < target_parts.len()
        && same(&base_parts[common], &target_parts[common])
    {
        common += 1;
    }
    let mut parts: Vec<String> = Vec::new();
    for _ in common..base_parts.len() {
        parts.push("..".to_owned());
    }
    parts.extend(target_parts[common..].iter().cloned());
    Some(parts.join(if cfg!(windows) { "\\" } else { "/" }))
}

/// `displayPath(workspace, target)`
pub fn display_path(workspace: &Path, target: &str) -> String {
    let base = resolve_lexical(workspace);
    let resolved = resolve_lexical(&base.join(target));
    if contains_lexically(&base, &resolved) {
        let relative = relative(&base, &resolved).unwrap_or_default();
        return if relative.is_empty() {
            ".".to_string()
        } else {
            relative
        };
    }
    let real_base = canonical_path(&base);
    let real_resolved = canonical_path(&resolved);
    if contains_lexically(&real_base, &real_resolved) {
        let relative = relative(&real_base, &real_resolved).unwrap_or_default();
        return if relative.is_empty() {
            ".".to_string()
        } else {
            relative
        };
    }
    resolved.to_string_lossy().to_string()
}

/// `searchRoot(workspace, target, allowOutsideWorkspace)`
///
/// rg 的 cwd 是 workspace：传工作区内相对路径可避免 8.3 短路径 / junction 导致
/// rg `getcwd()` 与绝对路径不匹配、使 `--glob` 忽略规则失效。
fn search_root(workspace: &Path, target: &str, allow_outside: bool) -> Result<String, String> {
    meow_patch::resolve_tool_path(workspace, target, allow_outside)?;
    let base = resolve_lexical(workspace);
    let absolute = resolve_lexical(&base.join(target));
    let relative = relative(&base, &absolute).unwrap_or_default();
    if relative.is_empty() {
        return Ok(".".to_string());
    }
    if !relative.starts_with("..") && !Path::new(&relative).is_absolute() {
        return Ok(relative);
    }
    Ok(absolute.to_string_lossy().to_string())
}

struct RipgrepRun {
    code: i32,
    stderr: String,
    stdout: String,
    timed_out: bool,
    stopped_early: bool,
}

/// `spawnRipgrep`：收满 limit 提前终止 rg（`stoppedEarly`）。
fn spawn_ripgrep(
    executable: &str,
    args: &[String],
    workspace: &Path,
    mut on_line: Option<&mut dyn FnMut(&str) -> bool>,
) -> Result<RipgrepRun, String> {
    let mut command = Command::new(executable);
    command
        .args(args)
        .current_dir(workspace)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000);
    }
    let mut child = command.spawn().map_err(|error| error.to_string())?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let (stderr_tx, stderr_rx) = mpsc::channel::<String>();
    if let Some(mut stream) = stderr {
        std::thread::spawn(move || {
            let mut text = String::new();
            let _ = stream.read_to_string(&mut text);
            let _ = stderr_tx.send(text);
        });
    } else {
        let _ = stderr_tx.send(String::new());
    }

    let deadline = Instant::now() + Duration::from_millis(SEARCH_TIMEOUT_MS);
    let mut timed_out = false;
    let mut stopped_early = false;
    let mut stdout_text = String::new();
    let mut pending = String::new();

    if let Some(stream) = stdout {
        let mut reader = BufReader::new(stream);
        let mut line = Vec::new();
        loop {
            if Instant::now() >= deadline {
                timed_out = true;
                let _ = child.kill();
                break;
            }
            line.clear();
            let read = match reader.read_until(b'\n', &mut line) {
                Ok(read) => read,
                Err(_) => break,
            };
            if read == 0 {
                break;
            }
            let mut text = String::from_utf8_lossy(&line).into_owned();
            while text.ends_with('\n') || text.ends_with('\r') {
                text.pop();
            }
            if text.is_empty() {
                continue;
            }
            match on_line.as_mut() {
                Some(callback) => {
                    pending.clear();
                    if !callback(&text) {
                        stopped_early = true;
                        let _ = child.kill();
                        break;
                    }
                }
                None => {
                    stdout_text.push_str(&text);
                    stdout_text.push('\n');
                }
            }
        }
    }
    let _ = pending.len();
    let status = child.wait();
    let code = status.ok().and_then(|value| value.code()).unwrap_or(-1);
    let stderr_text = stderr_rx
        .recv_timeout(Duration::from_millis(2_000))
        .unwrap_or_default();

    Ok(RipgrepRun {
        code,
        stderr: stderr_text,
        stdout: stdout_text,
        timed_out,
        stopped_early,
    })
}

/// code mode 用的结构化 grep 结果；只含 match 事件，不含 context 行。
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct GrepMatch {
    pub path: String,
    pub line: i64,
    pub text: String,
}

/// `grepMatches(workspace, target, pattern, options, signal, allowOutsideWorkspace)`
pub fn grep_matches(
    workspace: &Path,
    target: &str,
    pattern: &str,
    options: GrepOptions,
    allow_outside: bool,
) -> Result<Vec<GrepMatch>, String> {
    let normalized = meow_context::js::trim_js(pattern);
    if normalized.is_empty() {
        return Ok(Vec::new());
    }
    let absolute_target = search_root(workspace, target, allow_outside)?;
    let limit = normalize_results(options.max_results.as_ref(), DEFAULT_GREP_RESULTS);
    let mut args = vec![
        "--json".to_string(),
        "--no-messages".to_string(),
        "--color=never".to_string(),
        "--no-require-git".to_string(),
    ];
    args.extend(ignored_glob_args());
    if options.case_sensitive == Some(false) {
        args.push("--ignore-case".to_string());
    }
    if options.fixed == Some(true) {
        args.push("--fixed-strings".to_string());
    }
    args.push("--".to_string());
    args.push(normalized.to_string());
    args.push(absolute_target);

    let executable = resolve_ripgrep_path()?;
    let mut matches: Vec<GrepMatch> = Vec::new();
    let mut stopped = false;
    let run = {
        let mut on_line = |line: &str| -> bool {
            let Ok(event) = serde_json::from_str::<Value>(line) else {
                return true;
            };
            let data = event.get("data");
            let path_text = data
                .and_then(|data| data.get("path"))
                .and_then(|path| path.get("text"))
                .and_then(Value::as_str);
            let relative_path = path_text
                .map(|text| display_path(workspace, text))
                .unwrap_or_default();
            if event.get("type").and_then(Value::as_str) == Some("match")
                && !relative_path.is_empty()
            {
                matches.push(GrepMatch {
                    path: relative_path,
                    line: data
                        .and_then(|data| data.get("line_number"))
                        .and_then(Value::as_i64)
                        .unwrap_or(0),
                    text: data
                        .and_then(|data| data.get("lines"))
                        .and_then(|lines| lines.get("text"))
                        .and_then(Value::as_str)
                        .map(|text| strip_trailing_newline(text).to_string())
                        .unwrap_or_default(),
                });
                if matches.len() >= limit {
                    stopped = true;
                    return false;
                }
            }
            true
        };
        spawn_ripgrep(&executable, &args, workspace, Some(&mut on_line))?
    };
    let _ = stopped;
    if run.timed_out {
        return Err("Content search timed out.".to_string());
    }
    if run.code != 0 && run.code != 1 && !run.stopped_early {
        return Err(if run.stderr.trim().is_empty() {
            "ripgrep failed.".to_string()
        } else {
            run.stderr.trim().to_string()
        });
    }
    Ok(matches)
}

fn strip_trailing_newline(text: &str) -> &str {
    let mut end = text.len();
    if text[..end].ends_with('\n') {
        end -= 1;
    }
    if text[..end].ends_with('\r') {
        end -= 1;
    }
    &text[..end]
}

#[derive(Debug, Clone, Default)]
pub struct GrepOptions {
    pub fixed: Option<bool>,
    pub case_sensitive: Option<bool>,
    pub max_results: Option<Value>,
}

/// `globPaths(workspace, target, pattern, maxResults, signal, allowOutsideWorkspace)`
pub fn glob_paths(
    workspace: &Path,
    target: &str,
    pattern: &str,
    max_results: Option<&Value>,
    allow_outside: bool,
) -> Result<Vec<String>, String> {
    let normalized = meow_context::js::trim_js(pattern);
    if normalized.is_empty() {
        return Ok(Vec::new());
    }
    let absolute_target = search_root(workspace, target, allow_outside)?;
    let limit = normalize_results(max_results, DEFAULT_GLOB_RESULTS);
    let mut args = vec![
        "--files".to_string(),
        "--no-messages".to_string(),
        "--color=never".to_string(),
        "--no-require-git".to_string(),
    ];
    args.extend(ignored_glob_args());
    args.push("--glob".to_string());
    args.push(normalized.to_string());
    args.push("--".to_string());
    args.push(absolute_target);

    let executable = resolve_ripgrep_path()?;
    let run = spawn_ripgrep(&executable, &args, workspace, None)?;
    if run.timed_out {
        return Err("File search timed out.".to_string());
    }
    if run.code != 0 && run.code != 1 {
        return Err(if run.stderr.trim().is_empty() {
            "ripgrep failed.".to_string()
        } else {
            run.stderr.trim().to_string()
        });
    }
    let mut paths: Vec<String> = run
        .stdout
        .split('\n')
        .filter(|line| !line.is_empty())
        .map(|line| display_path(workspace, line))
        .collect();
    // `localeCompare(..., { sensitivity: "base" })`：忽略大小写；同级保持原顺序（sort 稳定）
    paths.sort_by_key(|path| path.to_lowercase());
    paths.truncate(limit);
    Ok(paths)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn results_limit_falls_back_and_caps() {
        assert_eq!(normalize_results(None, 100.0), 100);
        assert_eq!(normalize_results(Some(&serde_json::json!(0)), 100.0), 100);
        assert_eq!(normalize_results(Some(&serde_json::json!(7)), 100.0), 7);
        assert_eq!(
            normalize_results(Some(&serde_json::json!(9999)), 100.0),
            500
        );
    }

    #[test]
    fn display_path_keeps_workspace_relative_targets() {
        let workspace = std::env::temp_dir();
        assert_eq!(
            display_path(&workspace, "a/b.txt"),
            "a\\b.txt".replace('\\', std::path::MAIN_SEPARATOR_STR)
        );
    }

    #[test]
    fn ignored_globs_are_turned_into_negated_glob_args() {
        let args = ignored_glob_args();
        assert_eq!(args[0], "--glob");
        assert_eq!(args[1], "!.git/**");
        assert_eq!(args.len(), IGNORED_GLOBS.len() * 2);
    }
}
