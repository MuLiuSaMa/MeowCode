//! 提示词增量段与 shell 展示名（对齐 `src/agent/prompt-segments.ts`、`src/agent/exec/posix-shell.ts`）。
//!
//! 这两段字节会进每次主 Agent 请求：行为段在前、环境段在后（顺序即字节顺序），
//! 环境段里的 platform / shell / approval / today 都会随会话变化，所以口径必须逐字对齐。
//!
//! shell 展示名在 Node 里依赖宿主平台与文件系统探测（`defaultShellLabel` 会调
//! `resolvePosixShellSync`）。这里把三处不确定性都做成显式参数（平台、宿主平台、
//! `is_executable` 谓词），由调用方注入——旁路与 Node 跑在同一台机器上，注入真实值即可，
//! 契约测试则注入假值保证可重放。

pub mod instructions;
pub mod memory_section;
pub mod skills_index;

use std::fmt::Write as _;

/// `POSIX_SHELL_NAMES`：只有这些 basename 才被当作 `-c` 执行器。
const POSIX_SHELL_NAMES: [&str; 7] = ["zsh", "bash", "sh", "dash", "ksh", "ash", "mksh"];
const FALLBACK_POSIX_SHELLS: [&str; 3] = ["/bin/zsh", "/bin/bash", "/bin/sh"];

/// `defaultShellLabel` 的环境输入：`MEOWCODE_SHELL` 显式覆盖优先于 `$SHELL`。
#[derive(Debug, Default, Clone)]
pub struct ShellEnv {
    pub meowcode_shell: Option<String>,
    pub shell: Option<String>,
}

fn posix_basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

fn is_posix_absolute(path: &str) -> bool {
    path.starts_with('/')
}

/// `isPosixShellPath`：basename 小写后落在白名单里。
pub fn is_posix_shell_path(shell_path: &str) -> bool {
    let base = posix_basename(shell_path).to_lowercase();
    POSIX_SHELL_NAMES.contains(&base.as_str())
}

/// `resolvePosixShellSync`：`MEOWCODE_SHELL`（trim 后非空）→ `$SHELL`（绝对路径 + POSIX 兼容 +
/// 可执行）→ `/bin/zsh` → `/bin/bash` → `/bin/sh` → `/bin/sh`。
pub fn resolve_posix_shell(env: &ShellEnv, is_executable: &dyn Fn(&str) -> bool) -> String {
    let override_shell = env.meowcode_shell.as_deref().map(str::trim).unwrap_or("");
    if !override_shell.is_empty() {
        return override_shell.to_owned();
    }
    let user_shell = env.shell.as_deref().map(str::trim).unwrap_or("");
    if !user_shell.is_empty()
        && is_posix_absolute(user_shell)
        && is_posix_shell_path(user_shell)
        && is_executable(user_shell)
    {
        return user_shell.to_owned();
    }
    for candidate in FALLBACK_POSIX_SHELLS {
        if is_executable(candidate) {
            return candidate.to_owned();
        }
    }
    "/bin/sh".to_owned()
}

/// `defaultShellLabel`：win32 恒为 `PowerShell`；平台等于宿主平台时用解析出的 POSIX shell 的
/// basename；否则 darwin → `zsh`，其它 → `sh`。
pub fn default_shell_label(
    platform: &str,
    host_platform: &str,
    env: &ShellEnv,
    is_executable: &dyn Fn(&str) -> bool,
) -> String {
    if platform == "win32" {
        return "PowerShell".to_owned();
    }
    if platform == host_platform {
        return posix_basename(&resolve_posix_shell(env, is_executable)).to_owned();
    }
    if platform == "darwin" { "zsh" } else { "sh" }.to_owned()
}

/// `APPROVAL_LABELS`：未登记的档位回落成原始字符串（Node 的 `?? facts.approvalMode`）。
fn approval_label(mode: &str) -> &str {
    match mode {
        "read-only" => "read-only (no writes, no commands)",
        "ask" | "default" => "ask (writes and commands need approval)",
        "auto" => "auto (routine work runs, risky commands still ask)",
        "full" => "full access (no approvals)",
        other => other,
    }
}

/// `EnvironmentFacts`：`today` 缺省时取本机当天（`YYYY-MM-DD`）。
#[derive(Debug, Clone)]
pub struct EnvironmentFacts {
    pub workspace: String,
    pub platform: Option<String>,
    pub approval_mode: Option<String>,
    pub today: Option<String>,
    pub shell: Option<String>,
}

/// `BEHAVIOR_SEGMENT`：基线之外的「动作边界」，逐字照抄（含 `\u2264` 那个 ≤）。
pub const BEHAVIOR_SEGMENT: &str = "Working rules beyond the baseline:\n\
- Risky or hard-to-reverse actions (force-push, deleting others' work, history rewrites, publishing) need a go-ahead in this conversation; local reversible work does not ask.\n\
- Never revert uncommitted work; on worktree changes you did not cause, stop and ask.\n\
- A request to review is a review, not a summary: findings first with severity and path:line; if nothing is wrong, say so and name what you could not check.\n\
- When something fails, read the error and fix the cause before switching tactics; repeating the same call unchanged is not a diagnosis; never retry a denied call or bypass a denial.\n\
- Keep update_plan current for multi-step work; never a single-item plan; the UI renders it — never restate the checklist in prose.\n\
- On long silent stretches, post one \u{2264}12-word milestone note; never narrate calls the UI shows.";

/// `buildEnvironmentSegment`：环境一行流，字段用 ` · ` 连接。
pub fn build_environment_segment(
    facts: &EnvironmentFacts,
    host_platform: &str,
    env: &ShellEnv,
    is_executable: &dyn Fn(&str) -> bool,
) -> String {
    let platform = facts.platform.as_deref().unwrap_or(host_platform);
    let shell = match facts.shell.as_deref() {
        Some(shell) => shell.to_owned(),
        None => default_shell_label(platform, host_platform, env, is_executable),
    };
    let mode = facts.approval_mode.as_deref().unwrap_or("ask");
    let today = facts.today.clone().unwrap_or_else(today_local);
    let mut out = String::from("Environment: workspace ");
    out.push_str(&facts.workspace);
    out.push_str(" · ");
    out.push_str(platform);
    out.push_str(" · shell ");
    out.push_str(&shell);
    out.push_str(" · approval ");
    out.push_str(approval_label(mode));
    out.push_str(" · today ");
    out.push_str(&today);
    out.push('.');
    out
}

/// `buildAgentSegments`：行为段在前、环境段在后。
pub fn build_agent_segments(
    facts: &EnvironmentFacts,
    host_platform: &str,
    env: &ShellEnv,
    is_executable: &dyn Fn(&str) -> bool,
) -> Vec<String> {
    vec![
        BEHAVIOR_SEGMENT.to_owned(),
        build_environment_segment(facts, host_platform, env, is_executable),
    ]
}

/// 本机当天（`YYYY-MM-DD`）。Windows 走 `GetLocalTime`，其它平台按 UTC 近似——
/// 调用方在真实会话里应显式传 `today`，这条只是兜底。
pub fn today_local() -> String {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::SYSTEMTIME;
        use windows_sys::Win32::System::SystemInformation::GetLocalTime;
        // SAFETY：GetLocalTime 只写调用方提供的 SYSTEMTIME；零初始化的结构体是合法入参。
        let mut now: SYSTEMTIME = unsafe { std::mem::zeroed() };
        unsafe { GetLocalTime(&mut now) };
        let mut out = String::new();
        let _ = write!(out, "{:04}-{:02}-{:02}", now.wYear, now.wMonth, now.wDay);
        out
    }
    #[cfg(not(windows))]
    {
        let seconds = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_secs() as i64)
            .unwrap_or(0);
        let days = seconds.div_euclid(86_400);
        let (year, month, day) = civil_from_days(days);
        format!("{year:04}-{month:02}-{day:02}")
    }
}

#[cfg(not(windows))]
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    // Howard Hinnant 的 civil_from_days：1970-01-01 起的天数 → 年月日
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let day_of_year = z - era * 146_097;
    let year_of_era =
        (day_of_year - day_of_year / 1460 + day_of_year / 36_524 - day_of_year / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_year - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let mp = (5 * day_of_year + 2) / 153;
    let day = (day_of_year - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if month <= 2 { year + 1 } else { year }, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn never(_: &str) -> bool {
        false
    }

    #[test]
    fn shell_resolution_follows_the_documented_priority() {
        let env = ShellEnv {
            meowcode_shell: Some("  /opt/fish  ".to_owned()),
            shell: Some("/bin/bash".to_owned()),
        };
        assert_eq!(resolve_posix_shell(&env, &|_| true), "/opt/fish");

        let env = ShellEnv {
            meowcode_shell: Some("   ".to_owned()),
            shell: Some("/usr/bin/zsh".to_owned()),
        };
        assert_eq!(resolve_posix_shell(&env, &|_| true), "/usr/bin/zsh");
        // $SHELL 不是 POSIX 兼容 shell 时跳过
        let env = ShellEnv {
            meowcode_shell: None,
            shell: Some("/usr/bin/fish".to_owned()),
        };
        assert_eq!(resolve_posix_shell(&env, &|_| true), "/bin/zsh");
        // 全部探测失败回落 /bin/sh
        assert_eq!(resolve_posix_shell(&ShellEnv::default(), &never), "/bin/sh");
    }

    #[test]
    fn shell_labels_match_the_platform_rules() {
        let env = ShellEnv::default();
        assert_eq!(
            default_shell_label("win32", "linux", &env, &never),
            "PowerShell"
        );
        assert_eq!(default_shell_label("darwin", "linux", &env, &never), "zsh");
        assert_eq!(default_shell_label("freebsd", "linux", &env, &never), "sh");
        assert_eq!(default_shell_label("linux", "linux", &env, &never), "sh");
    }

    #[test]
    fn environment_segment_joins_fields_with_middle_dots() {
        let facts = EnvironmentFacts {
            workspace: "D:/repo".to_owned(),
            platform: Some("win32".to_owned()),
            approval_mode: Some("full".to_owned()),
            today: Some("2026-12-05".to_owned()),
            shell: Some("pwsh".to_owned()),
        };
        assert_eq!(
            build_environment_segment(&facts, "win32", &ShellEnv::default(), &never),
            "Environment: workspace D:/repo · win32 · shell pwsh · approval full access (no approvals) · today 2026-12-05."
        );
    }

    #[test]
    fn unknown_approval_mode_falls_back_to_the_raw_value() {
        let facts = EnvironmentFacts {
            workspace: "/w".to_owned(),
            platform: Some("linux".to_owned()),
            approval_mode: Some("weird".to_owned()),
            today: Some("2026-01-01".to_owned()),
            shell: Some("bash".to_owned()),
        };
        assert!(
            build_environment_segment(&facts, "linux", &ShellEnv::default(), &never)
                .contains("approval weird ·")
        );
    }

    #[test]
    fn agent_segments_put_behavior_before_environment() {
        let facts = EnvironmentFacts {
            workspace: "/w".to_owned(),
            platform: None,
            approval_mode: None,
            today: Some("2026-01-01".to_owned()),
            shell: Some("bash".to_owned()),
        };
        let segments = build_agent_segments(&facts, "linux", &ShellEnv::default(), &never);
        assert_eq!(segments.len(), 2);
        assert!(segments[0].starts_with("Working rules beyond the baseline:"));
        assert!(segments[1].starts_with("Environment: workspace /w"));
    }
}
