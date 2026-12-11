//! approval-rules.ts 与 command-policy.ts 共有的命令文本口径。
//!
//! 两个源文件各写了一份 `SHELL_META` / `normalizeCommand` / `commandMatchesPrefix`，
//! 内容逐字相同（command-policy.ts 的注释明确写着「与 approval-rules 同口径」）。
//! 这里合成一份，避免两处漂移。

use std::sync::LazyLock;

use meow_store::js::trim_js;
use regex::Regex;

use crate::js_regex::{js_test, js_transform};

/// `const SHELL_META = /[;&|><`$(){}[\]\n\r]/;`
const SHELL_META_JS: &str = r##"[;&|><`$(){}[\]\n\r]"##;

static SHELL_META: LazyLock<Regex> = LazyLock::new(|| js_test(SHELL_META_JS, false));

/// `/\s+/g`
const WHITESPACE_RUN_JS: &str = r"\s+";

static WHITESPACE_RUN: LazyLock<Regex> = LazyLock::new(|| js_transform(WHITESPACE_RUN_JS, false));

/// `command.trim().replace(/\s+/g, " ")`。
pub fn normalize_command(command: &str) -> String {
    WHITESPACE_RUN
        .replace_all(trim_js(command), " ")
        .into_owned()
}

/// `SHELL_META.test(text)`。
pub fn has_shell_meta(text: &str) -> bool {
    SHELL_META.is_match(text)
}

/// `command.trim().split(/\s+/).filter(Boolean)`。
pub fn split_whitespace(text: &str) -> Vec<&str> {
    WHITESPACE_RUN
        .split(trim_js(text))
        .filter(|token| !token.is_empty())
        .collect()
}

/// `commandMatchesPrefix`：含 shell 元字符的命令不匹配前缀，只允许精确匹配。
///
/// `prefix` 本身不做归一化——归一化后的命令必须以 `prefix` 原文开头。
pub fn command_matches_prefix(command: &str, prefix: &str) -> bool {
    let normalized = normalize_command(command);
    if has_shell_meta(&normalized) {
        return false;
    }
    normalized == prefix
        || normalized.starts_with(&format!("{prefix} "))
        || normalized.starts_with(&format!("{prefix}:"))
}
