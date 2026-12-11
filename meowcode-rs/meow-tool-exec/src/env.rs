//! 子进程环境（对齐 `src/agent/exec/env.ts`）。
//!
//! 命令默认不该继承用户的 API key / token：这里按 Node 的三道闸过滤
//! （安全名单 → 敏感词 → 敏感前缀），顺序与大小写口径都不能改 —— 少剔一个变量，
//! 模型就能用 `echo $env:XXX` 把用户凭据读进对话。

use std::sync::{OnceLock, RwLock};

use serde_json::{Map, Value};

/// 这些变量即使命中敏感词也保留（系统运行必需）。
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
    "HOME",
    "SHELL",
    "USER",
    "LOGNAME",
    "TMPDIR",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_CACHE_HOME",
    "NUMBER_OF_PROCESSORS",
    "PROCESSOR_ARCHITECTURE",
    "PROCESSOR_IDENTIFIER",
    "OS",
];

/// `(^|_)(KEY|KEYS|TOKEN|...)(_|$)` 的等价实现：按 `_` 切词后做整词匹配。
///
/// 不用正则引擎是因为 JS 的 `\b` 是 ASCII 语义，换成 Unicode 词边界会在
/// `éKEY` 这类名字上分叉；按 `_` 切词与原正则逐条等价（`_` 本身不构成词内容）。
const SENSITIVE_WORDS: &[&str] = &[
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

/// 只拦真正指向凭据的变量；AWS_REGION / NPM_CONFIG_* 这类普通配置继续继承。
const SENSITIVE_PREFIXES: &[&str] = &["KUBECONFIG", "PGPASSFILE", "NETRC"];

fn is_sensitive_name(key: &str) -> bool {
    let upper = key.to_uppercase();
    if SAFE_ENV_NAMES.contains(&upper.as_str()) {
        return false;
    }
    if upper.split('_').any(|word| SENSITIVE_WORDS.contains(&word)) {
        return true;
    }
    SENSITIVE_PREFIXES
        .iter()
        .any(|prefix| upper.starts_with(prefix))
}

/// `commandEnv(env)`：剔除 MeowCode 自身与用户凭据，保留系统 / 路径等基础变量。
pub fn command_env(env: &Map<String, Value>) -> Map<String, Value> {
    let mut result = Map::new();
    for (key, value) in env {
        if value.is_null() {
            continue;
        }
        if key.len() >= 9 && key[..9].eq_ignore_ascii_case("meowcode_") {
            continue;
        }
        if is_sensitive_name(key) {
            continue;
        }
        result.insert(key.clone(), value.clone());
    }
    result
}

/// 进程当前环境（按名字排序的稳定快照）。
///
/// 用 `std::env::vars()` 的插入顺序在 Windows 上不保证与 Node 的 `process.env` 一致；
/// 契约只钉「键集合 + 值」，所以这里排序后再用。
pub fn process_env() -> Map<String, Value> {
    let mut pairs: Vec<(String, String)> = std::env::vars().collect();
    pairs.sort_by(|left, right| left.0.cmp(&right.0));
    let mut map = Map::new();
    for (key, value) in pairs {
        map.insert(key, Value::from(value));
    }
    map
}

/// `withPythonUtf8Env(env)`：Python 的输出编码固定成 UTF-8。
///
/// 先删掉大小写变体（Windows 环境变量不区分大小写），否则同一个变量会出现两份。
pub fn with_python_utf8_env(env: &mut Map<String, Value>) {
    let stale: Vec<String> = env
        .keys()
        .filter(|key| {
            key.eq_ignore_ascii_case("PYTHONUTF8") || key.eq_ignore_ascii_case("PYTHONIOENCODING")
        })
        .cloned()
        .collect();
    for key in stale {
        env.remove(&key);
    }
    env.insert("PYTHONUTF8".to_string(), Value::from("1"));
    env.insert("PYTHONIOENCODING".to_string(), Value::from("utf-8"));
}

const PLAIN_OUTPUT_NAMES: &[&str] = &[
    "NO_COLOR",
    "TERM",
    "CLICOLOR",
    "CLICOLOR_FORCE",
    "FORCE_COLOR",
    "COLORTERM",
];

/// `withPlainOutputEnv(env)`：让子进程自己别输出彩色 / 花哨排版。
///
/// 比事后 strip 更划算 —— 这些字节根本不会被写出来，也就不会进采集上限和上下文。
/// `FORCE_COLOR` / `CLICOLOR` 必须删掉：父进程里设过的话会压过 `NO_COLOR`。
pub fn with_plain_output_env(env: &mut Map<String, Value>) {
    let stale: Vec<String> = env
        .keys()
        .filter(|key| {
            PLAIN_OUTPUT_NAMES
                .iter()
                .any(|name| key.eq_ignore_ascii_case(name))
        })
        .cloned()
        .collect();
    for key in stale {
        env.remove(&key);
    }
    env.insert("NO_COLOR".to_string(), Value::from("1"));
    env.insert("TERM".to_string(), Value::from("dumb"));
}

/// 机器人贡献者的运行时覆盖：`None` = 跟随进程 env（默认），
/// `Some(Some(dir))` = 强制注入该 hooks 目录，`Some(None)` = 强制不注入。
///
/// 服务器在启动与 `PUT /config/bot-contributor` 后写入：[`RuntimeSettings`] 是热切换的，
/// 而 [`with_bot_identity_env`] 在 shell / job 两条路径上都会调用、拿不到会话上下文，
/// 所以把一个**类型化的**开关放在这里，比让 `PUT` 去改进程 env（`set_var` 是 unsafe、
/// 且并发读有风险）更安全。
///
/// [`RuntimeSettings`]: https://docs.rs/meow-server
static BOT_HOOKS_OVERRIDE: OnceLock<RwLock<Option<Option<String>>>> = OnceLock::new();

fn bot_hooks_slot() -> &'static RwLock<Option<Option<String>>> {
    BOT_HOOKS_OVERRIDE.get_or_init(|| RwLock::new(None))
}

/// 设置运行时覆盖；`None` 恢复成「跟随进程 env」。
pub fn set_bot_hooks_override(hooks: Option<Option<String>>) {
    if let Ok(mut slot) = bot_hooks_slot().write() {
        *slot = hooks;
    }
}

/// 当前生效的钩子目录（`None` = 不注入）。
pub fn effective_bot_hooks(process: &Map<String, Value>) -> Option<String> {
    if let Some(override_value) = bot_hooks_slot().read().ok().and_then(|slot| slot.clone()) {
        return override_value.filter(|dir| !dir.trim().is_empty());
    }
    let hooks_dir = process
        .get("MEOWCODE_GIT_HOOKS_DIR")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let enabled = process
        .get("MEOWCODE_BOT_CONTRIBUTOR")
        .and_then(Value::as_str)
        == Some("1")
        && !hooks_dir.is_empty();
    enabled.then_some(hooks_dir)
}

/// `withBotIdentityEnv(env)`（对齐 `src/agent/exec/git-identity.ts`）。
///
/// 机器人贡献者开启时把 `core.hooksPath` 指到 MeowCode 的钩子目录；关闭时原样返回。
/// 必须套在 `commandEnv()` 外面：那里会剔掉一部分变量，套在里面会被清掉。
pub fn with_bot_identity_env(env: &mut Map<String, Value>, process: &Map<String, Value>) {
    let Some(hooks_dir) = effective_bot_hooks(process) else {
        return;
    };
    let stale: Vec<String> = env
        .keys()
        .filter(|key| {
            let upper = key.to_uppercase();
            upper == "GIT_CONFIG_COUNT"
                || (upper.starts_with("GIT_CONFIG_KEY_")
                    && upper[15..].chars().all(|c| c.is_ascii_digit()))
                || (upper.starts_with("GIT_CONFIG_VALUE_")
                    && upper[17..].chars().all(|c| c.is_ascii_digit()))
        })
        .cloned()
        .collect();
    for key in stale {
        env.remove(&key);
    }
    env.insert("GIT_CONFIG_COUNT".to_string(), Value::from("1"));
    env.insert(
        "GIT_CONFIG_KEY_0".to_string(),
        Value::from("core.hooksPath"),
    );
    env.insert("GIT_CONFIG_VALUE_0".to_string(), Value::from(hooks_dir));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> Map<String, Value> {
        pairs
            .iter()
            .map(|(key, value)| (key.to_string(), Value::from(*value)))
            .collect()
    }

    #[test]
    fn bot_hooks_override_wins_over_process_env() {
        let process = env(&[]);
        assert_eq!(effective_bot_hooks(&process), None);

        // `Some(None)` = 强制关闭，即使进程 env 开着
        set_bot_hooks_override(Some(None));
        let enabled_process = env(&[
            ("MEOWCODE_BOT_CONTRIBUTOR", "1"),
            ("MEOWCODE_GIT_HOOKS_DIR", "C:/hooks"),
        ]);
        assert_eq!(effective_bot_hooks(&enabled_process), None);

        // `Some(Some(dir))` = 强制开启，即使进程 env 没开
        set_bot_hooks_override(Some(Some("C:/other-hooks".to_owned())));
        assert_eq!(
            effective_bot_hooks(&process).as_deref(),
            Some("C:/other-hooks")
        );

        let mut command = Map::new();
        command.insert("PATH".to_owned(), Value::from("p"));
        with_bot_identity_env(&mut command, &process);
        assert_eq!(command["GIT_CONFIG_VALUE_0"], Value::from("C:/other-hooks"));

        // 回到跟随 env
        set_bot_hooks_override(None);
        assert_eq!(
            effective_bot_hooks(&enabled_process).as_deref(),
            Some("C:/hooks")
        );
    }

    #[test]
    fn safe_names_survive_even_when_they_look_sensitive() {
        let filtered = command_env(&env(&[("PATH", "p"), ("TEMP", "t"), ("HOME", "h")]));
        assert_eq!(filtered.len(), 3);
    }

    #[test]
    fn credential_shaped_names_are_dropped() {
        let filtered = command_env(&env(&[
            ("MY_API_KEY", "x"),
            ("GITHUB_TOKEN", "x"),
            ("AWS_REGION", "cn"),
            ("NPM_CONFIG_REGISTRY", "r"),
        ]));
        assert!(!filtered.contains_key("MY_API_KEY"));
        assert!(!filtered.contains_key("GITHUB_TOKEN"));
        assert!(filtered.contains_key("AWS_REGION"));
        assert!(filtered.contains_key("NPM_CONFIG_REGISTRY"));
    }

    #[test]
    fn meowcode_prefixed_variables_never_reach_the_child() {
        let filtered = command_env(&env(&[("MEOWCODE_SANDBOX", "{}"), ("MeowCode_X", "1")]));
        assert!(filtered.is_empty());
    }

    #[test]
    fn sensitive_prefixes_are_dropped() {
        let filtered = command_env(&env(&[
            ("KUBECONFIG", "k"),
            ("NETRC", "n"),
            ("PGPASSFILE", "p"),
        ]));
        assert!(filtered.is_empty());
    }

    #[test]
    fn python_and_plain_output_env_replace_case_variants() {
        let mut base = env(&[
            ("pythonutf8", "0"),
            ("PythonIoEncoding", "latin1"),
            ("FORCE_COLOR", "1"),
        ]);
        with_python_utf8_env(&mut base);
        with_plain_output_env(&mut base);
        assert_eq!(base.get("PYTHONUTF8").and_then(Value::as_str), Some("1"));
        assert_eq!(
            base.get("PYTHONIOENCODING").and_then(Value::as_str),
            Some("utf-8")
        );
        assert!(!base.contains_key("pythonutf8"));
        assert_eq!(base.get("NO_COLOR").and_then(Value::as_str), Some("1"));
        assert_eq!(base.get("TERM").and_then(Value::as_str), Some("dumb"));
        assert!(!base.contains_key("FORCE_COLOR"));
    }
}
