//! 执行面的输入/输出形状（对齐 `src/agent/exec/types.ts`）与 `runner-client.ts` 的参数拼装。
//!
//! `ExecSpec` 的字段顺序就是契约：`wrapExecSpec` 用 `{ ...spec, file, args, env, closeStdin,
//! windowsHide }` 重建，键序必须与 Node 的 `JSON.stringify` 逐字节一致。

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::errors::{SandboxConfigErrorCode, sandbox_error_message};
use crate::policy::normalize_sandbox_settings;
use crate::runner_args::{RunnerInvocation, build_runner_argv, resolve_executable_on_path};
use crate::types::{SandboxMode, SandboxSettings};
use crate::winpath;

/// 统一执行面的输入；只描述「怎么起进程、拿到什么字节」。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecSpec {
    pub file: String,
    pub args: Vec<String>,
    pub cwd: String,
    pub env: Map<String, Value>,
    #[serde(rename = "timeoutMs")]
    pub timeout_ms: i64,
    /// 每路（stdout / stderr 各自）的采集上限
    #[serde(rename = "maxCaptureBytes")]
    pub max_capture_bytes: usize,
    /// true = 子进程 stdin 直接 EOF（沙箱 runner 用）
    #[serde(rename = "closeStdin")]
    pub close_stdin: bool,
    #[serde(
        rename = "windowsHide",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub windows_hide: Option<bool>,
}

/// 执行结果：退出码、截断、超时、spawn 错误。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ExecResult {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub stdout_tail: Vec<u8>,
    pub stderr_tail: Vec<u8>,
    pub stdout_omitted_bytes: usize,
    pub stderr_omitted_bytes: usize,
    pub code: Option<i64>,
    pub timed_out: bool,
    pub aborted: bool,
    pub capped: bool,
    pub spawn_error: Option<String>,
    pub duration_ms: i64,
    pub timeout_ms: Option<i64>,
    pub sandbox_unavailable: Option<Unavailable>,
}

/// runner 缺失 / 策略不合法 / 非 win32：不执行，也不回退无沙箱。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Unavailable {
    pub code: String,
    pub detail: String,
}

/// `unavailable(code, detail)`：错误码文案 + ` (detail)` 拼装。
pub fn unavailable(code: SandboxConfigErrorCode, detail: &str) -> Unavailable {
    let message = sandbox_error_message(code);
    Unavailable {
        code: code.as_str().to_string(),
        detail: if detail.is_empty() {
            message.to_string()
        } else {
            format!("{message} ({detail})")
        },
    }
}

/// `defaultSandboxTempRoot()`
pub fn default_sandbox_temp_root(env: &Map<String, Value>) -> String {
    let base = match env.get("LOCALAPPDATA").and_then(Value::as_str) {
        // `??`：空串不是 nullish，会原样参与 join。
        Some(value) => value.to_string(),
        None => os_tmpdir(env),
    };
    winpath::join(&[base, "MeowCode".to_string(), "sandbox-temp".to_string()])
}

/// `os.tmpdir()` 的 Windows 分支：`TEMP || TMP || SystemRoot\temp`，并去掉末尾的一个反斜杠。
pub fn os_tmpdir(env: &Map<String, Value>) -> String {
    let mut path = env
        .get("TEMP")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .or_else(|| {
            env.get("TMP")
                .and_then(Value::as_str)
                .filter(|v| !v.is_empty())
        })
        .map(str::to_string)
        .or_else(|| {
            env.get("SystemRoot")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .map(|root| format!("{root}\\temp"))
        })
        .unwrap_or_default();
    if path.chars().count() > 1 && path.ends_with('\\') && !path.ends_with(":\\") {
        path.pop();
    }
    path
}

/// `sandboxRunnerPath()`：`module_dir` 是 `import.meta.url` 的等价入参。
pub fn sandbox_runner_path(env: &Map<String, Value>, module_dir: &str) -> String {
    match env.get("MEOWCODE_SANDBOX_RUNNER").and_then(Value::as_str) {
        Some(value) => value.to_string(),
        None => winpath::join(&[
            module_dir.to_string(),
            "windows".to_string(),
            "runner.js".to_string(),
        ]),
    }
}

/// `sandboxNodePath()`
pub fn sandbox_node_path(env: &Map<String, Value>, exec_path: &str) -> String {
    match env.get("MEOWCODE_SANDBOX_NODE").and_then(Value::as_str) {
        Some(value) => value.to_string(),
        None => exec_path.to_string(),
    }
}

/// `runnerEnv(base)`：桌面端 `process.execPath` 是 MeowCode.exe，没有 ELECTRON_RUN_AS_NODE
/// runner 会再弹一个应用窗口。键序 = base 的键序 + 新增键。
pub fn runner_env(
    base: &Map<String, Value>,
    process_env: &Map<String, Value>,
) -> Map<String, Value> {
    let mut out = base.clone();
    out.insert("ELECTRON_RUN_AS_NODE".to_string(), Value::from("1"));
    out.insert("NODE_NO_WARNINGS".to_string(), Value::from("1"));
    if let Some(value) = process_env
        .get("MEOWCODE_SANDBOX_KOFFI")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
    {
        out.insert("MEOWCODE_SANDBOX_KOFFI".to_string(), Value::from(value));
    }
    if let Some(value) = process_env
        .get("MEOWCODE_SANDBOX_DEBUG")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
    {
        out.insert("MEOWCODE_SANDBOX_DEBUG".to_string(), Value::from(value));
    }
    out
}

fn path_exists(path: &str) -> bool {
    std::fs::metadata(path).is_ok()
}

/// `wrapExecSpec(spec, settings)`：把普通 ExecSpec 换成「node runner.js -- ... exe」。
///
/// **runner 缺失 / 不可解析时返回 unavailable：绝不回退无沙箱执行。**
pub fn wrap_exec_spec(
    spec: &ExecSpec,
    settings: &SandboxSettings,
    env: &Map<String, Value>,
    module_dir: &str,
    exec_path: &str,
    platform: &str,
) -> Result<ExecSpec, Unavailable> {
    if platform != "win32" {
        return Err(unavailable(SandboxConfigErrorCode::NotWin32, platform));
    }
    let runner = sandbox_runner_path(env, module_dir);
    if !path_exists(&runner) {
        return Err(unavailable(SandboxConfigErrorCode::RunnerMissing, &runner));
    }
    let node = sandbox_node_path(env, exec_path);
    if !path_exists(&node) {
        return Err(unavailable(SandboxConfigErrorCode::RunnerMissing, &node));
    }
    let Some(executable) = resolve_executable_on_path(&spec.file, env, platform) else {
        return Err(unavailable(
            SandboxConfigErrorCode::RunnerMissing,
            &spec.file,
        ));
    };

    let temp_root = if settings.allow_temp {
        Some(default_sandbox_temp_root(env))
    } else {
        None
    };
    let argv = build_runner_argv(&RunnerInvocation::Run {
        workspace: spec.cwd.clone(),
        writable_roots: settings.writable_roots.clone(),
        temp_root,
        mode: SandboxMode::WorkspaceWrite,
        executable,
        args: spec.args.clone(),
    });

    let mut args = Vec::with_capacity(argv.len() + 1);
    args.push(runner);
    args.extend(argv);

    Ok(ExecSpec {
        file: node,
        args,
        cwd: spec.cwd.clone(),
        env: runner_env(&spec.env, env),
        timeout_ms: spec.timeout_ms,
        max_capture_bytes: spec.max_capture_bytes,
        close_stdin: true,
        windows_hide: Some(true),
    })
}

/// `runnerCaptureSpec(...)` 的固定参数：probe / revoke 走 64KB 上限。
pub const RUNNER_CAPTURE_MAX_BYTES: usize = 64 * 1024;

/// `cleanupOldSandboxTempDirs(now)`：清掉被硬杀后遗留超过 24h 的私有 temp。
pub fn cleanup_old_sandbox_temp_dirs(root: &str, now_ms: i64) -> usize {
    const MAX_TEMP_AGE_MS: i64 = 24 * 60 * 60 * 1000;
    let mut removed = 0usize;
    let Ok(entries) = std::fs::read_dir(root) else {
        // temp 根还不存在
        return 0;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.starts_with("mb-") {
            continue;
        }
        let target = winpath::join(&[root.to_string(), name]);
        let Ok(metadata) = std::fs::metadata(&target) else {
            // 目录被并发清理/占用：留给下一次
            continue;
        };
        let modified_ms = metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|duration| duration.as_millis() as i64)
            .unwrap_or(0);
        if now_ms - modified_ms > MAX_TEMP_AGE_MS && std::fs::remove_dir_all(&target).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// `failureDetail(result)`：probe / revoke 失败时给 UI 的 400 字以内摘要。
pub fn failure_detail(
    code: Option<i64>,
    timed_out: bool,
    spawn_error: Option<&str>,
    stdout: &[u8],
    stderr: &[u8],
) -> String {
    if timed_out {
        return "timed out".to_string();
    }
    if let Some(error) = spawn_error {
        return error.to_string();
    }
    let stderr = String::from_utf8_lossy(stderr).trim().to_string();
    let stdout = String::from_utf8_lossy(stdout).trim().to_string();
    let detail = if !stderr.is_empty() {
        stderr
    } else if !stdout.is_empty() {
        stdout
    } else {
        format!(
            "exit {}",
            code.map(|value| value.to_string())
                .unwrap_or_else(|| "null".to_string())
        )
    };
    crate::jsstr::slice_utf16(&detail, 400)
}

/// `setSandboxSettings` 的便捷封装：从 JSON 段拿一份 settings（server 侧配置入口）。
pub fn settings_from_json(raw: Option<&Value>, platform: &str) -> SandboxSettings {
    normalize_sandbox_settings(raw, platform)
}

/// 排序后的 env 快照：契约里需要「键集合完全相等」时用。
pub fn sorted_env(env: &Map<String, Value>) -> BTreeMap<String, String> {
    env.iter()
        .map(|(key, value)| (key.clone(), value.as_str().unwrap_or_default().to_string()))
        .collect()
}
