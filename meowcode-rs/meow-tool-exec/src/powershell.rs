//! PowerShell 执行面（对齐 `src/agent/exec/powershell.ts`）。
//!
//! preamble 的每一条都是为了「同一份代码在 5.1 和 7 上跑出同样行为」：
//! 编码、进度条、ANSI、原生命令参数传递、退出码残留。全部用 try/catch 包住 ——
//! 5.1 上没有 `$PSStyle` / `$PSNativeCommandArgumentPassing`，赋值会报错，
//! 但绝不能连累命令本身。

use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::Value;

/// PowerShell 5.1 默认按系统 OEM 码页输出；显式切到 UTF-8 才能和解码层对上。
pub const UTF8_OUTPUT_PREAMBLE: &str = concat!(
    "try { [Console]::OutputEncoding = [System.Text.Encoding]::UTF8 } catch { };\n",
    "try { $OutputEncoding = [System.Text.UTF8Encoding]::new($false) } catch { };\n",
    "try { $ProgressPreference = 'SilentlyContinue' } catch { };\n",
    "try { $PSStyle.OutputRendering = 'PlainText' } catch { };\n",
    "try { $PSNativeCommandArgumentPassing = 'Standard' } catch { };\n",
    "try { Remove-Variable LASTEXITCODE -ErrorAction SilentlyContinue } catch { };\n",
);

/// 退出码后缀：把原生命令的真实退出码变成 PowerShell 进程的退出码。
///
/// 必须**新起一行**：命令最后一行常是注释或 here-string 结束符 `'@`，
/// 接在同一行会被注释吞掉，或破坏 here-string 的边界。
pub const EXIT_CODE_SUFFIX: &str = "\nif ($null -ne $LASTEXITCODE) { exit $LASTEXITCODE }\n";

/// `powerShellArgv(command)`
pub fn power_shell_argv(command: &str) -> Vec<String> {
    let mut args = vec![
        "-NoLogo".to_string(),
        "-NoProfile".to_string(),
        "-NonInteractive".to_string(),
    ];
    if cfg!(windows) {
        // 只影响本进程执行 .ps1 文件：默认 Restricted 的机器上模型跑脚本会被拦，
        // 而 -Command 的内联代码本来就不受执行策略约束（这里是补上脚本那条路）。
        args.push("-ExecutionPolicy".to_string());
        args.push("Bypass".to_string());
    }
    args.push("-Command".to_string());
    args.push(format!("{UTF8_OUTPUT_PREAMBLE}{command}{EXIT_CODE_SUFFIX}"));
    args
}

static POWERSHELL_PROBE: OnceLock<Mutex<Option<String>>> = OnceLock::new();

fn probe_cache() -> &'static Mutex<Option<String>> {
    POWERSHELL_PROBE.get_or_init(|| Mutex::new(None))
}

/// 测试用：清掉探测缓存。
pub fn reset_powershell_probe_for_tests() {
    *probe_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
}

/// `resolvePowerShell()`：探测结果在一次进程生命周期内不会变，避免每条命令都付一次 spawn。
pub fn resolve_powershell() -> String {
    let process = crate::env::process_env();
    if let Some(override_path) = process.get("MEOWCODE_POWERSHELL").and_then(Value::as_str) {
        if !override_path.is_empty() {
            return override_path.to_string();
        }
    }
    let mut guard = probe_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if guard.is_none() {
        *guard = Some(find_powershell(&process));
    }
    guard
        .clone()
        .unwrap_or_else(|| "powershell.exe".to_string())
}

fn find_powershell(process: &serde_json::Map<String, Value>) -> String {
    let mut command = Command::new("pwsh.exe");
    command
        .args([
            "-NoLogo",
            "-NoProfile",
            "-Command",
            "$PSVersionTable.PSVersion.Major",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .env_clear()
        .envs(
            crate::env::command_env(process)
                .iter()
                .map(|(k, v)| (k.clone(), v.as_str().unwrap_or_default().to_string())),
        );
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000);
    }
    let Ok(mut child) = command.spawn() else {
        return "powershell.exe".to_string();
    };
    let deadline = Instant::now() + Duration::from_millis(5_000);
    loop {
        match child.try_wait() {
            // 探测进程同样不能继承完整环境（里面可能有服务商密钥），也不能无限等。
            Ok(Some(status)) => {
                return if status.success() {
                    "pwsh.exe".to_string()
                } else {
                    "powershell.exe".to_string()
                };
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return "powershell.exe".to_string();
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(_) => return "powershell.exe".to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn argv_wraps_the_command_with_the_utf8_preamble_and_exit_suffix() {
        let args = power_shell_argv("Get-ChildItem");
        assert_eq!(args[0], "-NoLogo");
        assert_eq!(args[1], "-NoProfile");
        assert_eq!(args[2], "-NonInteractive");
        let last = args.last().unwrap();
        assert!(last.starts_with(UTF8_OUTPUT_PREAMBLE));
        assert!(last.ends_with(EXIT_CODE_SUFFIX));
        assert!(last.contains("Get-ChildItem"));
    }

    #[test]
    fn execution_policy_bypass_is_windows_only() {
        let args = power_shell_argv("x");
        assert_eq!(
            args.contains(&"-ExecutionPolicy".to_string()),
            cfg!(windows)
        );
    }
}
