//! `src/agent/sandbox/runner-args.ts`：server 与 runner 共用的 argv 编解码。
//!
//! `--` 之后永远是完整 argv 数组；`buildWindowsCommandLine` 的 MSVCRT 引用规则
//! 决定受限进程实际拿到的命令行，必须逐字节一致（引用错了就是把参数注入变成命令注入）。

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::jsstr::is_js_space;
use crate::types::SandboxMode;
use crate::winpath;

/// `SandboxRunnerArgumentError`
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxRunnerArgumentError {
    pub message: String,
}

impl SandboxRunnerArgumentError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }

    pub fn name(&self) -> &'static str {
        "SandboxRunnerArgumentError"
    }
}

impl std::fmt::Display for SandboxRunnerArgumentError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}", self.message)
    }
}

impl std::error::Error for SandboxRunnerArgumentError {}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action")]
pub enum RunnerInvocation {
    #[serde(rename = "run")]
    Run {
        workspace: String,
        #[serde(rename = "writableRoots")]
        writable_roots: Vec<String>,
        /// null = --no-temp（不授予私有临时目录）
        #[serde(rename = "tempRoot")]
        temp_root: Option<String>,
        mode: SandboxMode,
        executable: String,
        args: Vec<String>,
    },
    #[serde(rename = "revoke")]
    Revoke {
        workspace: String,
        #[serde(rename = "writableRoots")]
        writable_roots: Vec<String>,
    },
}

impl RunnerInvocation {
    pub fn workspace(&self) -> &str {
        match self {
            Self::Run { workspace, .. } | Self::Revoke { workspace, .. } => workspace,
        }
    }

    pub fn writable_roots(&self) -> &[String] {
        match self {
            Self::Run { writable_roots, .. } | Self::Revoke { writable_roots, .. } => {
                writable_roots
            }
        }
    }
}

/// `buildRunnerArgv(invocation)`
pub fn build_runner_argv(invocation: &RunnerInvocation) -> Vec<String> {
    let mut argv = vec![
        "--workspace".to_string(),
        invocation.workspace().to_string(),
    ];
    for root in invocation.writable_roots() {
        argv.push("--writable".to_string());
        argv.push(root.clone());
    }
    match invocation {
        RunnerInvocation::Revoke { .. } => {
            argv.push("--revoke".to_string());
        }
        RunnerInvocation::Run {
            temp_root,
            mode,
            executable,
            args,
            ..
        } => {
            match temp_root {
                None => argv.push("--no-temp".to_string()),
                Some(root) => {
                    argv.push("--temp".to_string());
                    argv.push(root.clone());
                }
            }
            argv.push("--mode".to_string());
            argv.push(mode_str(*mode).to_string());
            argv.push("--".to_string());
            argv.push(executable.clone());
            argv.extend(args.iter().cloned());
        }
    }
    argv
}

fn mode_str(mode: SandboxMode) -> &'static str {
    match mode {
        SandboxMode::Off => "off",
        SandboxMode::WorkspaceWrite => "workspace-write",
        SandboxMode::ReadOnly => "read-only",
    }
}

/// `parseRunnerArgv(argv)`
pub fn parse_runner_argv(argv: &[String]) -> Result<RunnerInvocation, SandboxRunnerArgumentError> {
    let mut workspace: Option<String> = None;
    let mut mode: Option<String> = None;
    let mut revoke = false;
    let mut temp_root: Option<Option<String>> = None;
    let mut writable_roots: Vec<String> = Vec::new();
    let mut command: Vec<String> = Vec::new();

    let mut index = 0usize;
    while index < argv.len() {
        let token = argv[index].as_str();
        if token == "--" {
            command = argv[index + 1..].to_vec();
            break;
        }
        if token == "--revoke" {
            revoke = true;
            index += 1;
            continue;
        }
        if token == "--no-temp" {
            temp_root = Some(None);
            index += 1;
            continue;
        }
        let Some(value) = argv.get(index + 1) else {
            return Err(SandboxRunnerArgumentError::new(format!(
                "missing value after {token}"
            )));
        };
        index += 2;
        match token {
            "--workspace" => workspace = Some(value.clone()),
            "--writable" => writable_roots.push(value.clone()),
            "--temp" => temp_root = Some(Some(value.clone())),
            "--mode" => mode = Some(value.clone()),
            _ => {
                return Err(SandboxRunnerArgumentError::new(format!(
                    "unknown argument: {token}"
                )));
            }
        }
    }

    let Some(workspace) = workspace else {
        return Err(SandboxRunnerArgumentError::new("missing --workspace"));
    };
    if revoke {
        return Ok(RunnerInvocation::Revoke {
            workspace,
            writable_roots,
        });
    }
    let parsed_mode = match mode.as_deref() {
        Some("workspace-write") => SandboxMode::WorkspaceWrite,
        Some("read-only") => SandboxMode::ReadOnly,
        other => {
            return Err(SandboxRunnerArgumentError::new(format!(
                "unknown mode: {}",
                other.unwrap_or("undefined")
            )));
        }
    };
    let Some(temp_root) = temp_root else {
        return Err(SandboxRunnerArgumentError::new(
            "missing --temp or --no-temp",
        ));
    };
    let Some(executable) = command.first().cloned() else {
        return Err(SandboxRunnerArgumentError::new("missing command after --"));
    };
    Ok(RunnerInvocation::Run {
        workspace,
        writable_roots,
        temp_root,
        mode: parsed_mode,
        executable,
        args: command[1..].to_vec(),
    })
}

/// `resolveExecutableOnPath(file, env, platform)`
///
/// 沙箱 runner 的 `CreateProcessAsUserW` 需要绝对路径，所以这里必须真的去 PATH 里翻。
pub fn resolve_executable_on_path(
    file: &str,
    env: &Map<String, Value>,
    platform: &str,
) -> Option<String> {
    if file.is_empty() {
        return None;
    }
    let mut candidates: Vec<String> = Vec::new();
    if winpath::is_absolute(file) || file.contains('/') || file.contains('\\') {
        candidates.push(file.to_string());
    } else {
        let path_value = env
            .get("PATH")
            .and_then(Value::as_str)
            .or_else(|| env.get("Path").and_then(Value::as_str))
            .unwrap_or("");
        for dir in path_value
            .split(winpath::DELIMITER)
            .filter(|part| !part.is_empty())
        {
            candidates.push(winpath::join(&[dir.to_string(), file.to_string()]));
            if platform == "win32" && winpath::extname(file).is_empty() {
                candidates.push(winpath::join(&[dir.to_string(), format!("{file}.exe")]));
            }
        }
        if platform == "win32" {
            let system_root = env
                .get("SystemRoot")
                .and_then(Value::as_str)
                .or_else(|| env.get("SYSTEMROOT").and_then(Value::as_str));
            if let Some(system_root) = system_root {
                candidates.push(winpath::join(&[
                    system_root.to_string(),
                    "System32".to_string(),
                    file.to_string(),
                ]));
                if winpath::extname(file).is_empty() {
                    candidates.push(winpath::join(&[
                        system_root.to_string(),
                        "System32".to_string(),
                        format!("{file}.exe"),
                    ]));
                }
                // Windows PowerShell 5.1 不在 System32 根下，PATH 偶尔也不带它
                candidates.push(winpath::join(&[
                    system_root.to_string(),
                    "System32".to_string(),
                    "WindowsPowerShell".to_string(),
                    "v1.0".to_string(),
                    file.to_string(),
                ]));
                if winpath::extname(file).is_empty() {
                    candidates.push(winpath::join(&[
                        system_root.to_string(),
                        "System32".to_string(),
                        "WindowsPowerShell".to_string(),
                        "v1.0".to_string(),
                        format!("{file}.exe"),
                    ]));
                }
            }
        }
    }

    for candidate in candidates {
        // 无权限/瞬时消失的候选继续看下一个。
        if let Ok(metadata) = std::fs::metadata(&candidate) {
            if metadata.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// `buildWindowsCommandLine(file, args)`：MSVCRT 引用规则，绝不做 shell 插值。
pub fn build_windows_command_line(file: &str, args: &[String]) -> String {
    let mut parts = Vec::with_capacity(args.len() + 1);
    parts.push(quote_windows_arg(file));
    for arg in args {
        parts.push(quote_windows_arg(arg));
    }
    parts.join(" ")
}

fn quote_windows_arg(arg: &str) -> String {
    let needs_quote = arg.is_empty() || arg.chars().any(|ch| is_js_space(ch) || ch == '"');
    if !needs_quote {
        return arg.to_string();
    }
    let mut result = String::from("\"");
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        if ch == '\\' {
            backslashes += 1;
            continue;
        }
        if ch == '"' {
            result.push_str(&"\\".repeat(backslashes * 2 + 1));
            result.push('"');
            backslashes = 0;
            continue;
        }
        result.push_str(&"\\".repeat(backslashes));
        result.push(ch);
        backslashes = 0;
    }
    result.push_str(&"\\".repeat(backslashes * 2));
    result.push('"');
    result
}
