//! Shell 命令执行（对齐 `src/agent/exec/shell.ts`）。
//!
//! Windows 走 PowerShell，POSIX 走系统 shell；采集后按「UTF-8 + 系统码页回退」解码。
//! 头 + 尾拼回一段可读文本：中间被省略的部分必须显式标出来，
//! 直接首尾相接的话模型会把两段读成连在一起的一句话。

use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use meow_sandbox::exec::{ExecResult, ExecSpec};
use meow_sandbox::policy::get_sandbox_settings;
use meow_sandbox::runner_args::resolve_executable_on_path;
use meow_sandbox::types::SandboxMode;
use serde_json::{Map, Value};

use crate::capture::{CaptureOutcome, OnTimeout, run_capture};
use crate::encoding::{CleanSink, decode_command_output, get_legacy_output_label};
use crate::types::{DEFAULT_COMMAND_TIMEOUT_MS, MAX_COMMAND_OUTPUT_BYTES};
/// `run_command` 的单次沙箱覆盖：bypass 只用于「用户批准后沙箱外重试一次」。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SandboxOverride {
    Enforce,
    Bypass,
}

/// `runShellCommand(options)`
pub struct ShellRunOptions {
    pub workspace: String,
    pub command: String,
    pub timeout_ms: i64,
    pub sandbox: Option<SandboxOverride>,
    pub aborted: Option<Arc<AtomicBool>>,
    /// 超时不杀：把子进程交给调用方继续当后台任务跑。
    pub on_timeout: Option<OnTimeout>,
}

/// `ShellRunResult`
#[derive(Debug, Clone, Default)]
pub struct ShellRunResult {
    pub exec: ExecResult,
    /// 超时后已移交给后台任务
    pub promoted: bool,
    pub stdout_text: String,
    pub stderr_text: String,
    /// 工具回执的合并形态；与迁移前逐字节一致。
    pub combined: String,
    /// 这次执行是否真的经过沙箱 runner
    pub sandboxed: bool,
}

/// `runShellCommand(options)`
pub fn run_shell_command(options: ShellRunOptions) -> ShellRunResult {
    let is_windows = cfg!(windows);
    let process = crate::env::process_env();
    let executable = if is_windows {
        crate::powershell::resolve_powershell()
    } else {
        crate::posix_shell::resolve_posix_shell_sync(&process)
    };
    let args = if is_windows {
        crate::powershell::power_shell_argv(&options.command)
    } else {
        crate::posix_shell::posix_shell_argv(&options.command)
    };
    let legacy_label = get_legacy_output_label();

    let mut base_env = crate::env::command_env(&process);
    crate::env::with_python_utf8_env(&mut base_env);
    if is_windows {
        base_env.insert("POWERSHELL_TELEMETRY_OPTOUT".to_string(), Value::from("1"));
    }
    crate::env::with_bot_identity_env(&mut base_env, &process);
    crate::env::with_plain_output_env(&mut base_env);

    let spec = ExecSpec {
        file: executable,
        args,
        cwd: options.workspace.clone(),
        env: base_env,
        timeout_ms: if options.timeout_ms > 0 {
            options.timeout_ms
        } else {
            DEFAULT_COMMAND_TIMEOUT_MS
        },
        max_capture_bytes: MAX_COMMAND_OUTPUT_BYTES,
        // 没有 stdin 通道：交互式命令（Read-Host / pause / git commit 无 -m）必须立刻拿 EOF，
        // 否则只会挂满整个超时时间
        close_stdin: true,
        windows_hide: None,
    };

    let settings = get_sandbox_settings();
    let wants_sandbox = settings.enabled && options.sandbox != Some(SandboxOverride::Bypass);

    if wants_sandbox {
        return run_sandboxed(spec, &settings, &process, &legacy_label);
    }

    let hook = options.on_timeout;
    let outcome = run_capture(&spec, options.aborted.clone(), hook);
    finish(outcome, &legacy_label, is_windows)
}

fn finish(
    outcome: CaptureOutcome,
    legacy_label: &Option<String>,
    is_windows: bool,
) -> ShellRunResult {
    let exec = outcome.exec;
    let stdout_text = merge_tail(
        decode_command_output(&exec.stdout, legacy_label.as_deref()),
        &exec.stdout_tail,
        exec.stdout_omitted_bytes,
        is_windows,
        legacy_label.as_deref(),
    );
    let stderr_text = merge_tail(
        decode_command_output(&exec.stderr, legacy_label.as_deref()),
        &exec.stderr_tail,
        exec.stderr_omitted_bytes,
        is_windows,
        legacy_label.as_deref(),
    );
    let parts: Vec<&str> = [stdout_text.as_str(), stderr_text.as_str()]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect();
    let combined = if parts.is_empty() {
        "(no output)".to_string()
    } else {
        parts.join("\n--- stderr ---\n")
    };
    ShellRunResult {
        exec,
        promoted: outcome.promoted,
        stdout_text,
        stderr_text,
        combined,
        sandboxed: false,
    }
}

fn merge_tail(
    head: String,
    tail: &[u8],
    omitted: usize,
    is_windows: bool,
    legacy_label: Option<&str>,
) -> String {
    if tail.is_empty() {
        return head;
    }
    let tail_text = decode_command_output(tail, legacy_label);
    if tail_text.is_empty() {
        return head;
    }
    let filter_hint = if is_windows {
        "Select-Object -First, Select-String"
    } else {
        "head, tail, grep"
    };
    format!(
        "{head}\n... [{omitted} bytes omitted here; output kept its first and last part — filter it in the command ({filter_hint}) to see the middle]\n{tail_text}"
    )
}

/// 沙箱路径：隔离手段全部由 `meow-sandbox` 提供，这里不做任何放宽。
///
/// **不可用时如实报 `sandboxUnavailable`，绝不回退无沙箱执行。**
fn run_sandboxed(
    spec: ExecSpec,
    settings: &meow_sandbox::types::SandboxSettings,
    process: &Map<String, Value>,
    legacy_label: &Option<String>,
) -> ShellRunResult {
    let platform = crate::posix_shell::current_platform();
    if platform != "win32" {
        return unavailable_result(meow_sandbox::exec::unavailable(
            meow_sandbox::errors::SandboxConfigErrorCode::NotWin32,
            platform,
        ));
    }
    let Some(executable) = resolve_executable_on_path(&spec.file, &spec.env, platform) else {
        return unavailable_result(meow_sandbox::exec::unavailable(
            meow_sandbox::errors::SandboxConfigErrorCode::RunnerMissing,
            &spec.file,
        ));
    };
    let temp_root = if settings.allow_temp {
        Some(meow_sandbox::exec::default_sandbox_temp_root(process))
    } else {
        None
    };
    let env = meow_sandbox::exec::runner_env(&spec.env, process);
    let request = meow_sandbox::win::SandboxRunRequest {
        workspace: spec.cwd.clone(),
        writable_roots: settings.writable_roots.clone(),
        temp_root,
        mode: SandboxMode::WorkspaceWrite,
        executable,
        args: spec.args.clone(),
        env,
        timeout_ms: spec.timeout_ms.clamp(0, u32::MAX as i64) as u32,
        max_capture_bytes: spec.max_capture_bytes,
    };
    let outcome = meow_sandbox::win::run_sandboxed(&request);
    let mut result = finish(
        CaptureOutcome {
            exec: outcome.result,
            promoted: false,
        },
        legacy_label,
        true,
    );
    result.sandboxed = true;
    result
}

fn unavailable_result(unavailable: meow_sandbox::exec::Unavailable) -> ShellRunResult {
    ShellRunResult {
        exec: ExecResult {
            sandbox_unavailable: Some(unavailable),
            ..ExecResult::default()
        },
        promoted: false,
        stdout_text: String::new(),
        stderr_text: String::new(),
        combined: String::new(),
        sandboxed: false,
    }
}

/// 采集侧的可复用入口（测试与工具层都可能直接用）。
pub fn new_sink(limit: usize) -> CleanSink {
    CleanSink::new(limit)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_tail_marks_the_omitted_middle() {
        let merged = merge_tail("HEAD".to_string(), b"TAIL", 42, true, None);
        assert!(merged.starts_with("HEAD\n... [42 bytes omitted here;"));
        assert!(merged.contains("(Select-Object -First, Select-String)"));
        assert!(merged.ends_with("\nTAIL"));
    }

    #[test]
    fn merge_tail_is_a_no_op_without_a_tail() {
        assert_eq!(merge_tail("HEAD".to_string(), b"", 0, false, None), "HEAD");
    }

    #[test]
    fn empty_streams_fall_back_to_the_no_output_marker() {
        let outcome = CaptureOutcome::default();
        let result = finish(outcome, &None, true);
        assert_eq!(result.combined, "(no output)");
    }
}
