//! `src/agent/exec/shell-guidance.ts`：工具描述与定向纠错。
//!
//! 工具描述逐字节对齐：它会进每次模型请求，任何标点变化都会让缓存前缀失效。
//! 定向纠错只在「写错的那一次」付一行 token —— 系统提示词按预算只留了「怎么搜 / 怎么读」，
//! 塞不进 PowerShell 速查。

use std::sync::OnceLock;

use regex::bytes::Regex;
use serde_json::Map;

/// 按 JS 正则语义编译：大小写不敏感 + ASCII 词边界 / ASCII 数字类。
///
/// 必须用 `regex::bytes`：这些模式里有取反字符类（补集），
/// 关掉 Unicode 后它们能匹配非法 UTF-8 字节，只有 bytes 版正则允许。
fn js_regex(pattern: &str) -> Regex {
    regex::bytes::RegexBuilder::new(pattern)
        .case_insensitive(true)
        .unicode(false)
        .build()
        .expect("shell-guidance 的模式是静态且合法的")
}

/// `runCommandToolDescription(platform)`
pub fn run_command_tool_description(
    platform: &str,
    env: &Map<String, serde_json::Value>,
) -> String {
    if platform == "win32" {
        return WINDOWS_DESCRIPTION.to_string();
    }
    let shell_name = crate::posix_shell::default_shell_label(platform, env);
    format!(
        "Run a shell command in the workspace ({shell_name} -c). Routine commands run automatically; only destructive ones (disk, system, shutdown) ask first. Long output keeps head and tail; full log is saved under .meowcode/tool-output/. A command that is still running at its timeout is not killed: it becomes a background job and you get its id, so long builds and test suites can be waited on with job wait. background=true starts a long-running job (dev server, watcher) in a terminal and returns immediately. {}",
        POSIX_TAIL
    )
}

const WINDOWS_DESCRIPTION: &str = concat!(
    "Run a PowerShell command in the workspace. Routine commands run automatically; only destructive ones (disk, registry, shutdown) ask first. Long output keeps head and tail; full log is saved under .meowcode/tool-output/. When the command sandbox is enabled, writes outside the workspace and configured extra roots are blocked; a blocked command may ask once to retry outside the sandbox. A command that is still running at its timeout is not killed: it becomes a background job and you get its id, so long builds and test suites can be waited on with job wait. background=true starts a long-running job (dev server, watcher) in a terminal and returns immediately. ",
    "This is PowerShell, not bash: no rm -rf / export / cat / grep -r — use Remove-Item -Recurse -Force, $env:NAME='value', Get-Content, Select-String. Windows PowerShell 5.1 has no && or ||: chain with ';'. There is no stdin, so interactive prompts (Read-Host, pause, git commit without -m) hang until the timeout; for an interactive program (REPL, TUI, password-style prompt) restart it with background=true and drive it with job input instead. ",
    "Edit files with edit_file/multi_edit, never by piping through PowerShell (Get-Content | Set-Content, Out-File and '>' rewrite every byte and can truncate the target). For many files at once use run_code or the project's own formatter. The shell is for build/test/run and for projecting large output (Select-Object, Select-String)."
);

const POSIX_TAIL: &str = concat!(
    "Commands run in a non-interactive POSIX shell with no stdin, so interactive prompts (read, password prompts, git commit without -m) hang until the timeout. ",
    "Edit files with edit_file/multi_edit, never by overwriting through shell redirection unless creating a generated artifact. For many files at once use run_code or the project's own formatter. The shell is for build/test/run and for projecting large output (head, tail, grep)."
);

struct MisuseRule {
    pattern: &'static str,
    hint: &'static str,
}

const WINDOWS_SHELL_MISUSE_HINTS: &[MisuseRule] = &[
    MisuseRule {
        pattern: r"is not recognized as the name of a cmdlet|The term '[^']*' is not recognized",
        hint: "PowerShell doesn't have that command: Get-ChildItem (ls/find), Get-Content (cat/head/tail), Select-String (grep), Remove-Item -Recurse -Force (rm -rf), Copy-Item/Move-Item (cp/mv).",
    },
    MisuseRule {
        pattern: r"'&&' is not a valid separator|unexpected token '&&'|token '&&' is not a valid statement separator",
        hint: "Windows PowerShell 5.1 has no && / ||: chain the steps with ';' (or make separate run_command calls).",
    },
    MisuseRule {
        pattern: r"(^|\n)\s*(export|sudo|chmod|chown|apt|apt-get|brew)\b",
        hint: "Bash built-ins don't exist here: set env vars with $env:NAME='value', and there is no sudo (the process already runs as you).",
    },
];

const POSIX_SHELL_MISUSE_HINTS: &[MisuseRule] = &[MisuseRule {
    pattern: r"(?:command not found|not found)[^\n]*(?:Get-ChildItem|Get-Content|Select-String|Remove-Item|Write-Output|Set-Content|Copy-Item|Move-Item)|(?:Get-ChildItem|Get-Content|Select-String|Remove-Item|Write-Output|Set-Content|Copy-Item|Move-Item)\s*:\s*(?:command )?not found",
    hint: "This is a POSIX shell, not PowerShell: use ls/find, cat/head/tail, grep/rg, rm -rf, cp/mv, and export NAME=value.",
}];

fn windows_rules() -> &'static Vec<(Regex, &'static str)> {
    static CACHE: OnceLock<Vec<(Regex, &'static str)>> = OnceLock::new();
    CACHE.get_or_init(|| {
        WINDOWS_SHELL_MISUSE_HINTS
            .iter()
            .map(|rule| (js_regex(rule.pattern), rule.hint))
            .collect()
    })
}

fn posix_rules() -> &'static Vec<(Regex, &'static str)> {
    static CACHE: OnceLock<Vec<(Regex, &'static str)>> = OnceLock::new();
    CACHE.get_or_init(|| {
        POSIX_SHELL_MISUSE_HINTS
            .iter()
            .map(|rule| (js_regex(rule.pattern), rule.hint))
            .collect()
    })
}

/// `shellMisuseHint(output, platform)`
pub fn shell_misuse_hint(output: &str, platform: &str) -> Option<&'static str> {
    let rules = if platform == "win32" {
        windows_rules()
    } else {
        posix_rules()
    };
    for (pattern, hint) in rules {
        if pattern.is_match(output.as_bytes()) {
            return Some(hint);
        }
    }
    None
}

/// `commandTimeoutHint(platform)`：超时最常见的原因就是命令在等 stdin。
pub fn command_timeout_hint(platform: &str) -> &'static str {
    if platform == "win32" {
        "If it was waiting for input (Read-Host, pause, a password prompt, git commit without -m), there is no stdin — pass the flags instead, or restart it with background=true and use job input to drive the program. If it is a dev server or watcher, use background=true."
    } else {
        "If it was waiting for input (read, a password prompt, git commit without -m), there is no stdin — pass the flags instead. If it is a dev server or watcher, use background=true."
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_description_mentions_powershell_constraints() {
        let text = run_command_tool_description("win32", &Map::new());
        assert!(text.starts_with("Run a PowerShell command in the workspace."));
        assert!(text.contains("This is PowerShell, not bash"));
        assert!(text.contains("Windows PowerShell 5.1 has no && or ||"));
        assert!(text.ends_with("(Select-Object, Select-String)."));
    }

    #[test]
    fn posix_description_carries_the_shell_label() {
        let text = run_command_tool_description("linux", &Map::new());
        assert!(text.starts_with("Run a shell command in the workspace (sh -c)."));
        assert!(text.contains("non-interactive POSIX shell with no stdin"));
    }

    #[test]
    fn windows_misuse_hints_match_the_three_shapes() {
        let unknown = shell_misuse_hint(
            "foo : The term 'foo' is not recognized as the name of a cmdlet",
            "win32",
        );
        assert!(
            unknown
                .unwrap()
                .starts_with("PowerShell doesn't have that command")
        );
        let separator =
            shell_misuse_hint("The token '&&' is not a valid statement separator", "win32");
        assert!(separator.unwrap().contains("no && / ||"));
        let bash = shell_misuse_hint("sudo: not recognized", "win32");
        assert!(bash.unwrap().starts_with("Bash built-ins don't exist here"));
        assert!(shell_misuse_hint("everything is fine", "win32").is_none());
    }

    #[test]
    fn posix_misuse_hint_points_back_to_posix_tools() {
        let hint = shell_misuse_hint("Get-Content: command not found", "linux");
        assert!(
            hint.unwrap()
                .starts_with("This is a POSIX shell, not PowerShell")
        );
        assert!(shell_misuse_hint("ls: command not found", "linux").is_none());
    }

    #[test]
    fn timeout_hint_is_platform_specific() {
        assert!(command_timeout_hint("win32").contains("job input"));
        assert!(!command_timeout_hint("linux").contains("job input"));
    }
}
