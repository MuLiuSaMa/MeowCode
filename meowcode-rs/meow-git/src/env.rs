//! 子进程环境（↔ `src/agent/exec/env.ts` 与 `src/agent/exec/git-identity.ts`）。
//!
//! 两道处理，顺序与 Node 完全一致：
//! 1. [`command_env`]：剔除 MeowCode 自身变量与用户凭据（API key / token / secret…）；
//! 2. [`with_bot_identity_env`]：机器人贡献者开启时注入 `core.hooksPath`。
//!
//! 第 2 步必须套在第 1 步外面：`commandEnv` 会清掉 `MEOWCODE_*`，也会按敏感词误伤
//! `GIT_CONFIG_VALUE_0` 这类注入；顺序反了注入就没了。

use std::collections::HashMap;
use std::ffi::OsString;

use meow_store::js::trim_js;

/// 即使命中敏感词也保留（系统运行必需）。
const SAFE_ENV_NAMES: &[&str] = &[
    "PATH",
    "PATHEXT",
    "SYSTEMROOT",
    "WINDIR",
    "COMSPEC",
    "TEMP",
    "TMP",
    "USERPROFILE",
    "HOMEDRIVE",
    "HOMEPATH",
    "APPDATA",
    "LOCALAPPDATA",
    "NUMBER_OF_PROCESSORS",
    "PROCESSOR_ARCHITECTURE",
    "PROCESSOR_IDENTIFIER",
    "OS",
];

/// 凭据类变量的单词段（`(^|_)(KEY|TOKEN|…)(_|$)`）。
const SENSITIVE_SEGMENTS: &[&str] = &[
    "KEY",
    "KEYS",
    "TOKEN",
    "TOKENS",
    "SECRET",
    "SECRETS",
    "PASSWORD",
    "PASSWD",
    "CREDENTIAL",
    "CREDENTIALS",
    "AUTH",
    "COOKIE",
    "SESSION",
];

/// 只拦真正指向凭据的变量前缀；`AWS_REGION` / `NPM_CONFIG_*` 这类普通配置继续继承。
const SENSITIVE_PREFIXES: &[&str] = &["KUBECONFIG", "PGPASSFILE", "NETRC"];

/// `commandEnv()`：剔除 MeowCode 自身与用户凭据，保留系统/路径等基础变量。
pub fn command_env() -> Vec<(OsString, OsString)> {
    let mut out: Vec<(OsString, OsString)> = Vec::new();
    let mut seen: HashMap<String, usize> = HashMap::new();
    for (key, value) in std::env::vars_os() {
        let key_text = key.to_string_lossy();
        if key_text.to_lowercase().starts_with("meowcode_") {
            continue;
        }
        let upper = key_text.to_uppercase();
        if !SAFE_ENV_NAMES.contains(&upper.as_str()) {
            if is_sensitive_name(&upper) {
                continue;
            }
            if SENSITIVE_PREFIXES
                .iter()
                .any(|prefix| upper.starts_with(prefix))
            {
                continue;
            }
        }
        // Windows 环境块大小写不敏感：同名不同大小写的变量只留最后一个（与 Node 的
        // `process.env` 字典一致），否则同一次 spawn 里会出现两个 Path/PATH。
        if let Some(index) = seen.get(&upper) {
            out[*index] = (key, value);
        } else {
            seen.insert(upper, out.len());
            out.push((key, value));
        }
    }
    out
}

/// `(^|_)(KEY|TOKEN|…)(_|$)` 的等价：按 `_` 切段，任一段命中即敏感。
fn is_sensitive_name(upper: &str) -> bool {
    upper
        .split('_')
        .any(|segment| SENSITIVE_SEGMENTS.contains(&segment))
}

/// 逐键覆盖（大小写不敏感地删旧键，再追加）。
fn set_env(env: &mut Vec<(OsString, OsString)>, key: &str, value: &str) {
    let upper = key.to_uppercase();
    env.retain(|(existing, _)| existing.to_string_lossy().to_uppercase() != upper);
    env.push((OsString::from(key), OsString::from(value)));
}

/// `runGit` 的完整环境：`commandEnv()` + git 专用开关。
///
/// `GIT_TERMINAL_PROMPT=0` 是关键：没凭据时 push/pull 立刻失败，不会挂在终端提示上。
pub fn git_env() -> Vec<(OsString, OsString)> {
    let mut env = command_env();
    set_env(&mut env, "GIT_PAGER", "cat");
    set_env(&mut env, "GIT_TERMINAL_PROMPT", "0");
    set_env(&mut env, "GIT_EDITOR", "true");
    set_env(&mut env, "GIT_MERGE_AUTOEDIT", "no");
    set_env(&mut env, "GIT_OPTIONAL_LOCKS", "0");
    env
}

/// 机器人贡献者：开启后 git 提交带上 Co-authored-by（靠 `core.hooksPath` 注入）。
///
/// Node 侧 `enabled` 是模块级状态，还能被 `PUT /config/bot-contributor` 热切换；
/// 这里只读进程启动时的环境变量——旁路进程拿不到那个设置路由（见 crate 文档的偏差说明）。
fn bot_hooks_dir() -> Option<String> {
    let raw = std::env::var("MEOWCODE_GIT_HOOKS_DIR").unwrap_or_default();
    let hooks = trim_js(&raw);
    let enabled = std::env::var("MEOWCODE_BOT_CONTRIBUTOR").unwrap_or_default() == "1";
    (enabled && !hooks.is_empty()).then(|| hooks.to_owned())
}

/// `GIT_CONFIG_COUNT` / `GIT_CONFIG_KEY_<n>` / `GIT_CONFIG_VALUE_<n>`：注入前先清掉，
/// 否则 Windows 上大小写不敏感的旧键会和新的撞车。
fn is_git_config_slot(key: &str) -> bool {
    let upper = key.to_uppercase();
    let Some(rest) = upper.strip_prefix("GIT_CONFIG_") else {
        return false;
    };
    if rest == "COUNT" {
        return true;
    }
    for prefix in ["KEY_", "VALUE_"] {
        if let Some(digits) = rest.strip_prefix(prefix) {
            return !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit());
        }
    }
    false
}

/// `withBotIdentityEnv()`：开启时把 `core.hooksPath` 指到 MeowCode 的钩子目录。
pub fn with_bot_identity_env(mut env: Vec<(OsString, OsString)>) -> Vec<(OsString, OsString)> {
    let Some(hooks) = bot_hooks_dir() else {
        return env;
    };
    env.retain(|(key, _)| !is_git_config_slot(&key.to_string_lossy()));
    env.push((OsString::from("GIT_CONFIG_COUNT"), OsString::from("1")));
    env.push((
        OsString::from("GIT_CONFIG_KEY_0"),
        OsString::from("core.hooksPath"),
    ));
    env.push((OsString::from("GIT_CONFIG_VALUE_0"), OsString::from(hooks)));
    env
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credential_shaped_names_are_dropped_but_safe_names_survive() {
        assert!(is_sensitive_name("OPENAI_API_KEY"));
        assert!(is_sensitive_name("GITHUB_TOKEN"));
        assert!(is_sensitive_name("AUTH"));
        assert!(is_sensitive_name("AWS_SESSION_TOKEN"));
        assert!(!is_sensitive_name("AWS_REGION"));
        assert!(!is_sensitive_name("NPM_CONFIG_REGISTRY"));
        assert!(!is_sensitive_name("TOKENIZER"));
        assert!(SAFE_ENV_NAMES.contains(&"PATH"));
    }

    #[test]
    fn git_config_slots_are_recognised_case_insensitively() {
        assert!(is_git_config_slot("GIT_CONFIG_COUNT"));
        assert!(is_git_config_slot("git_config_key_12"));
        assert!(is_git_config_slot("GIT_CONFIG_VALUE_0"));
        assert!(!is_git_config_slot("GIT_CONFIG_KEY_X"));
        assert!(!is_git_config_slot("GIT_CONFIG"));
    }

    #[test]
    fn git_env_pins_the_interactive_knobs() {
        let env = git_env();
        let value = |key: &str| {
            env.iter()
                .find(|(name, _)| name.to_string_lossy().eq_ignore_ascii_case(key))
                .map(|(_, value)| value.to_string_lossy().into_owned())
        };
        assert_eq!(value("GIT_TERMINAL_PROMPT").as_deref(), Some("0"));
        assert_eq!(value("GIT_PAGER").as_deref(), Some("cat"));
        assert_eq!(value("GIT_OPTIONAL_LOCKS").as_deref(), Some("0"));
    }
}
