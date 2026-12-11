//! git 子进程执行器（↔ `git.ts` 的 `runGit`）。
//!
//! 与 Node 对齐的四件事：
//! - 固定参数前缀 `--no-pager -c core.quotepath=false`；
//! - stdout 按字节收集，超过上限时按调用方意愿**截断返回**或报错；
//! - 超时 / 输出超限都要杀掉整棵进程树（`killProcessTree`），不留孤儿进程；
//! - 非 0 退出把 stderr 尾部当消息、按 [`crate::error::classify`] 分类。
//!
//! 实现是同步的：spawn 后用 5ms 轮询 `try_wait`，两个读线程分别收集 stdout/stderr。
//! Node 的 `data` 事件在这里由读线程替代，截断点按「累计字节数」判断——与 Node 的
//! chunk 边界不同属于已知偏差，但 `truncatePatch` 会在 512KB 处再切一次，正常 UI 无感。

use std::io::{Read, Write};
use std::process::{ChildStdout, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use meow_store::js::trim_js;

use crate::env::{command_env, git_env};
use crate::error::{GitError, GitErrorCode, classify};

/// stdout 收集上限：status/log 这类必须完整的输出超限要报错。
pub const MAX_STDOUT_BYTES: usize = 4 * 1024 * 1024;
/// stderr 只留尾部这么多字节（与 Node 的 `MAX_STDERR_BYTES` 一致）。
const MAX_STDERR_BYTES: usize = 64 * 1024;

pub const TIMEOUT_READ_MS: u64 = 15_000;
pub const TIMEOUT_WRITE_MS: u64 = 30_000;
pub const TIMEOUT_COMMIT_MS: u64 = 120_000;
pub const TIMEOUT_REMOTE_MS: u64 = 60_000;

#[derive(Debug, Clone)]
pub struct RunOptions {
    /// 通过 stdin 传入（commit 消息等）。
    pub input: Option<String>,
    pub timeout_ms: u64,
    /// stdout 上限（字节）。
    pub max_stdout_bytes: usize,
    /// 允许「输出超限」时返回**部分结果**而不是报错：只给 diff/show 这类天然可截断的读取用。
    pub truncate_stdout: bool,
}

impl Default for RunOptions {
    fn default() -> Self {
        Self {
            input: None,
            timeout_ms: TIMEOUT_READ_MS,
            max_stdout_bytes: MAX_STDOUT_BYTES,
            truncate_stdout: false,
        }
    }
}

impl RunOptions {
    pub fn read() -> Self {
        Self::default()
    }

    pub fn write() -> Self {
        Self {
            timeout_ms: TIMEOUT_WRITE_MS,
            ..Self::default()
        }
    }

    pub fn commit() -> Self {
        Self {
            timeout_ms: TIMEOUT_COMMIT_MS,
            ..Self::default()
        }
    }

    pub fn remote() -> Self {
        Self {
            timeout_ms: TIMEOUT_REMOTE_MS,
            ..Self::default()
        }
    }

    /// 可截断读取（diff / show）：上限比补丁预算多一点，让 `truncatePatch` 能切在预算内。
    pub fn truncatable(max_stdout_bytes: usize) -> Self {
        Self {
            truncate_stdout: true,
            max_stdout_bytes,
            ..Self::default()
        }
    }
}

pub struct RunResult {
    pub stdout: Vec<u8>,
    pub stderr: String,
    pub truncated: bool,
}

#[derive(Default)]
struct OutputBuffer {
    data: Vec<u8>,
    truncated: bool,
}

/// 执行 git。非 0 退出统一返回 `GitError`（分类见 [`crate::error::classify`]）。
pub fn run_git(cwd: &str, args: &[String], options: &RunOptions) -> Result<RunResult, GitError> {
    let mut command = Command::new("git");
    command
        .arg("--no-pager")
        .arg("-c")
        .arg("core.quotepath=false")
        .args(args);
    command.current_dir(cwd);
    command.env_clear();
    command.envs(git_env());
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // 与 Node 的 windowsHide: true 对齐：控制台程序不弹窗
        command.creation_flags(0x0800_0000);
    }

    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            let message = error.to_string();
            return Err(if error.kind() == std::io::ErrorKind::NotFound {
                GitError::with_detail(
                    GitErrorCode::GitUnavailable,
                    "Git is not installed or not on PATH.",
                    message,
                )
            } else {
                GitError::new(GitErrorCode::GitFailed, message)
            });
        }
    };
    let pid = child.id();

    // 消息走 stdin：避开 argv 长度与引号问题。写线程独立，防止子进程先吐大量输出造成死锁。
    if let Some(mut stdin) = child.stdin.take() {
        let input = options.input.clone();
        std::thread::spawn(move || {
            if let Some(text) = input {
                let _ = stdin.write_all(text.as_bytes());
            }
            let _ = stdin.flush();
        });
    }

    let stdout_state = Arc::new(Mutex::new(OutputBuffer::default()));
    let stderr_state = Arc::new(Mutex::new(Vec::<u8>::new()));
    let stdout_handle = spawn_stdout_reader(
        child.stdout.take(),
        Arc::clone(&stdout_state),
        options.max_stdout_bytes,
    );
    let stderr_handle = spawn_stderr_reader(child.stderr.take(), Arc::clone(&stderr_state));

    let started = Instant::now();
    let mut killed_at: Option<Instant> = None;
    let mut timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {}
            Err(_) => {
                // 等待本身失败：强行收尸，按「被杀」处理
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
        let now = Instant::now();
        match killed_at {
            None => {
                let truncated = stdout_state
                    .lock()
                    .map(|buffer| buffer.truncated)
                    .unwrap_or(false);
                if truncated {
                    // 输出已超限：Node 在这一刻就杀掉进程树，不再读剩下的字节
                    kill_process_tree(pid);
                    killed_at = Some(now);
                } else if now.saturating_duration_since(started)
                    >= Duration::from_millis(options.timeout_ms)
                {
                    timed_out = true;
                    kill_process_tree(pid);
                    killed_at = Some(now);
                }
            }
            Some(at) => {
                // taskkill 都没能结束它（权限/竞态）：直接 kill 句柄兜底
                if now.saturating_duration_since(at) >= Duration::from_secs(5) {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    };

    if let Some(handle) = stdout_handle {
        let _ = handle.join();
    }
    if let Some(handle) = stderr_handle {
        let _ = handle.join();
    }

    let (stdout, truncated) = match stdout_state.lock() {
        Ok(buffer) => (buffer.data.clone(), buffer.truncated),
        Err(poisoned) => {
            let buffer = poisoned.into_inner();
            (buffer.data.clone(), buffer.truncated)
        }
    };
    let stderr_bytes = match stderr_state.lock() {
        Ok(buffer) => buffer.clone(),
        Err(poisoned) => poisoned.into_inner().clone(),
    };
    let stderr = String::from_utf8_lossy(&stderr_bytes).into_owned();

    if timed_out {
        return Err(GitError::new(
            GitErrorCode::Timeout,
            format!("Git command timed out after {}ms.", options.timeout_ms),
        ));
    }
    if truncated && !options.truncate_stdout {
        return Err(GitError::new(
            GitErrorCode::GitFailed,
            format!(
                "git {} produced more than {} of output; narrow it down (single file / fewer paths).",
                args.first().map(String::as_str).unwrap_or(""),
                limit_label(options.max_stdout_bytes)
            ),
        ));
    }

    let code = status.and_then(|status| status.code());
    if truncated || code == Some(0) {
        return Ok(RunResult {
            stdout,
            stderr,
            truncated,
        });
    }

    let tail = tail_chars(trim_js(&stderr), 500);
    let message = if tail.is_empty() {
        format!(
            "git {} failed (exit {})",
            args.first().map(String::as_str).unwrap_or(""),
            code.map_or_else(|| "null".to_owned(), |code| code.to_string())
        )
    } else {
        tail.clone()
    };
    Err(GitError::with_detail(classify(&stderr), message, tail))
}

fn spawn_stdout_reader(
    stream: Option<ChildStdout>,
    state: Arc<Mutex<OutputBuffer>>,
    cap: usize,
) -> Option<std::thread::JoinHandle<()>> {
    let mut stream = stream?;
    Some(std::thread::spawn(move || {
        let mut chunk = [0u8; 64 * 1024];
        loop {
            match stream.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(read) => {
                    let mut buffer = match state.lock() {
                        Ok(buffer) => buffer,
                        Err(poisoned) => poisoned.into_inner(),
                    };
                    if buffer.truncated {
                        // 已经截断：继续把管道读空，否则 git 会卡在写满的管道上
                        continue;
                    }
                    let room = cap.saturating_sub(buffer.data.len());
                    if read > room {
                        buffer.data.extend_from_slice(&chunk[..room]);
                        buffer.truncated = true;
                    } else {
                        buffer.data.extend_from_slice(&chunk[..read]);
                    }
                }
            }
        }
    }))
}

fn spawn_stderr_reader(
    stream: Option<std::process::ChildStderr>,
    state: Arc<Mutex<Vec<u8>>>,
) -> Option<std::thread::JoinHandle<()>> {
    let mut stream = stream?;
    Some(std::thread::spawn(move || {
        let mut chunk = [0u8; 16 * 1024];
        loop {
            match stream.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(read) => {
                    let mut buffer = match state.lock() {
                        Ok(buffer) => buffer,
                        Err(poisoned) => poisoned.into_inner(),
                    };
                    buffer.extend_from_slice(&chunk[..read]);
                    if buffer.len() > MAX_STDERR_BYTES {
                        let excess = buffer.len() - MAX_STDERR_BYTES;
                        buffer.drain(..excess);
                    }
                }
            }
        }
    }))
}

/// 杀掉整棵进程树：Windows 走 `taskkill /T /F`（与 `killProcessTree` 同一口径），
/// 其它平台先试进程组、失败就退化成单进程 kill。失败只当没发生——超时路径上不允许
/// 因为 kill 失败把错误码带偏。
fn kill_process_tree(pid: u32) {
    #[cfg(windows)]
    {
        let mut command = Command::new("taskkill");
        command
            .args(["/pid", &pid.to_string(), "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        command.env_clear();
        command.envs(command_env());
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000);
        let _ = command.status();
    }
    #[cfg(not(windows))]
    {
        let _ = Command::new("kill")
            .args(["-9", &format!("-{pid}")])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

/// `Math.round(max / 1MB) MB` 或 `Math.max(1, Math.round(max / 1KB)) KB`。
fn limit_label(max_bytes: usize) -> String {
    if max_bytes >= 1024 * 1024 {
        format!("{}MB", (max_bytes as f64 / 1_048_576.0).round() as u64)
    } else {
        format!(
            "{}KB",
            (((max_bytes as f64) / 1024.0).round() as u64).max(1)
        )
    }
}

/// `stderr.trim().slice(-500)`：按字符取尾部（git 消息里出现星平面字符的概率可忽略）。
fn tail_chars(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        text.to_owned()
    } else {
        text.chars().skip(count - max_chars).collect()
    }
}

/// `args` 的字符串向量（调用方写起来短一点）。
pub(crate) fn argv(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| (*item).to_owned()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_limit_labels_match_the_node_message() {
        assert_eq!(limit_label(4 * 1024 * 1024), "4MB");
        assert_eq!(limit_label(512 * 1024), "512KB");
        assert_eq!(limit_label(640 * 1024), "640KB");
    }

    #[test]
    fn tail_keeps_the_last_characters() {
        assert_eq!(tail_chars("abcdef", 3), "def");
        assert_eq!(tail_chars("ab", 3), "ab");
        assert_eq!(tail_chars("中文消息", 2), "消息");
    }
}
