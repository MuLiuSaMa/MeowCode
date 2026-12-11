//! 非 Windows 平台的 POSIX shell 解析（对齐 `src/agent/exec/posix-shell.ts`）。
//!
//! 只接受 POSIX 兼容的 shell 当 `$SHELL` 来源：把 fish / nushell 当 `-c` 执行器
//! 会在第一条管道上就炸，而模型看不出区别。

use serde_json::{Map, Value};

const POSIX_SHELL_NAMES: &[&str] = &["zsh", "bash", "sh", "dash", "ksh", "ash", "mksh"];
const FALLBACK_POSIX_SHELLS: &[&str] = &["/bin/zsh", "/bin/bash", "/bin/sh"];

/// `isPosixShellPath(shellPath)`
pub fn is_posix_shell_path(shell_path: &str) -> bool {
    let base = shell_path.rsplit('/').next().unwrap_or(shell_path);
    POSIX_SHELL_NAMES.contains(&base.to_lowercase().as_str())
}

fn is_executable(path: &str) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        match std::fs::metadata(path) {
            Ok(info) => info.is_file() && info.permissions().mode() & 0o111 != 0,
            Err(_) => false,
        }
    }
    #[cfg(not(unix))]
    {
        std::fs::metadata(path)
            .map(|info| info.is_file())
            .unwrap_or(false)
    }
}

/// `resolvePosixShellSync(env)`
pub fn resolve_posix_shell_sync(env: &Map<String, Value>) -> String {
    if let Some(override_path) = env.get("MEOWCODE_SHELL").and_then(Value::as_str) {
        let trimmed = override_path.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    if let Some(user_shell) = env.get("SHELL").and_then(Value::as_str) {
        let trimmed = user_shell.trim();
        if !trimmed.is_empty()
            && trimmed.starts_with('/')
            && is_posix_shell_path(trimmed)
            && is_executable(trimmed)
        {
            return trimmed.to_string();
        }
    }
    for candidate in FALLBACK_POSIX_SHELLS {
        if is_executable(candidate) {
            return candidate.to_string();
        }
    }
    "/bin/sh".to_string()
}

/// `posixShellArgv(command)`：非交互执行单条命令。
///
/// 不加载登录 / 交互 rc：`.zshrc` 的欢迎语会污染 stdout，也会拖慢每次工具调用。
pub fn posix_shell_argv(command: &str) -> Vec<String> {
    vec!["-c".to_string(), command.to_string()]
}

/// `defaultShellLabel(platform, env)`：环境段与工具描述里展示的 shell 名。
pub fn default_shell_label(platform: &str, env: &Map<String, Value>) -> String {
    if platform == "win32" {
        return "PowerShell".to_string();
    }
    if platform == current_platform() {
        let resolved = resolve_posix_shell_sync(env);
        return resolved.rsplit('/').next().unwrap_or(&resolved).to_string();
    }
    if platform == "darwin" {
        "zsh".to_string()
    } else {
        "sh".to_string()
    }
}

/// `process.platform`
pub fn current_platform() -> &'static str {
    if cfg!(windows) {
        "win32"
    } else if cfg!(target_os = "macos") {
        "darwin"
    } else {
        "linux"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_posix_shells_are_accepted() {
        assert!(is_posix_shell_path("/usr/bin/zsh"));
        assert!(is_posix_shell_path("/bin/sh"));
        assert!(!is_posix_shell_path("/usr/bin/fish"));
        assert!(!is_posix_shell_path("/opt/nushell"));
    }

    #[test]
    fn argv_is_a_single_dash_c_invocation() {
        assert_eq!(posix_shell_argv("echo hi"), vec!["-c", "echo hi"]);
    }

    #[test]
    fn explicit_override_wins() {
        let env: Map<String, Value> = [("MEOWCODE_SHELL".to_string(), Value::from("/opt/bash"))]
            .into_iter()
            .collect();
        assert_eq!(resolve_posix_shell_sync(&env), "/opt/bash");
    }

    #[test]
    fn label_is_powershell_on_windows() {
        assert_eq!(default_shell_label("win32", &Map::new()), "PowerShell");
        assert_eq!(default_shell_label("darwin", &Map::new()), "zsh");
        assert_eq!(default_shell_label("linux", &Map::new()), "sh");
    }
}
