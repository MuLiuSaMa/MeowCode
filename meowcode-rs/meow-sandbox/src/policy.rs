//! `src/agent/sandbox/policy.ts`：settings.json / env 里的沙箱段归一化。
//!
//! **非法值一律回落到关闭，绝不静默当已开**——这是整个沙箱的 fail-closed 起点，
//! 所以每一条判定都照抄 Node 的比较语义（`=== true`、`!== false`、`Number.isFinite`、
//! `Math.round` 的 half-up），不做任何「更宽容」的改写。

use std::sync::Mutex;

use serde_json::{Map, Value};

use crate::jsstr::js_trim;
use crate::types::{
    DEFAULT_SANDBOX_TIMEOUT_MS, MAX_SANDBOX_TIMEOUT_MS, MIN_SANDBOX_TIMEOUT_MS, SandboxMode,
    SandboxSettings,
};
use crate::winpath;

/// `Math.round`：half-up（`-2.5 → -2`），与 Rust 的 `f64::round`（half-away-from-zero）不同。
fn js_round(value: f64) -> f64 {
    let floor = value.floor();
    // `x - floor(x)` 对有限 double 恒精确，所以不会踩 `(x + 0.5).floor()` 的经典坑。
    if value - floor >= 0.5 {
        floor + 1.0
    } else {
        floor
    }
}

/// `normalizeSandboxSettings(raw, platform)`
pub fn normalize_sandbox_settings(raw: Option<&Value>, platform: &str) -> SandboxSettings {
    let empty = Map::new();
    let parsed: &Map<String, Value> = match raw {
        Some(Value::Object(map)) => map,
        // `raw && typeof raw === "object" && !Array.isArray(raw)`：数组 / null / 原始值都当空对象。
        _ => &empty,
    };

    let mode_supported = match parsed.get("mode") {
        None => true,
        Some(Value::String(mode)) => mode == "workspace-write",
        Some(_) => false,
    };
    let enabled = matches!(parsed.get("enabled"), Some(Value::Bool(true)))
        && platform == "win32"
        && mode_supported;
    let writable_roots = normalize_roots(parsed.get("writableRoots"), platform);
    let allow_temp = !matches!(parsed.get("allowTemp"), Some(Value::Bool(false)));
    let grant_timeout_ms = match parsed.get("grantTimeoutMs") {
        Some(Value::Number(number)) => {
            let value = number.as_f64().unwrap_or(f64::NAN);
            if value.is_finite() {
                let rounded = js_round(value);
                (rounded.max(MIN_SANDBOX_TIMEOUT_MS as f64) as i64).min(MAX_SANDBOX_TIMEOUT_MS)
            } else {
                DEFAULT_SANDBOX_TIMEOUT_MS
            }
        }
        _ => DEFAULT_SANDBOX_TIMEOUT_MS,
    };
    let confirm_delete = matches!(parsed.get("confirmDelete"), Some(Value::Bool(true)));

    SandboxSettings {
        enabled,
        mode: SandboxMode::WorkspaceWrite,
        writable_roots,
        allow_temp,
        grant_timeout_ms,
        confirm_delete,
    }
}

fn normalize_roots(raw: Option<&Value>, platform: &str) -> Vec<String> {
    let Some(Value::Array(items)) = raw else {
        return Vec::new();
    };
    let mut seen: Vec<String> = Vec::new();
    let mut roots: Vec<String> = Vec::new();
    for item in items {
        let Value::String(text) = item else { continue };
        let value = js_trim(text);
        if value.is_empty() || !winpath::is_absolute(value) {
            continue;
        }
        // 大小写去重只在 win32 生效；`isAbsolute` 永远按 win32 语义（Node 用的是运行平台）。
        let key = if platform == "win32" {
            value.to_lowercase()
        } else {
            value.to_string()
        };
        if seen.contains(&key) {
            continue;
        }
        seen.push(key);
        roots.push(value.to_string());
    }
    roots
}

/// `readSandboxSettingsFromEnv(env)` 的结果：解析失败要记一行 `console.error`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvSettingsOutcome {
    pub settings: SandboxSettings,
    /// 解析失败时的整行日志；成功为 `None`。
    pub log_line: Option<String>,
}

pub const INVALID_ENV_LOG_PREFIX: &str = "[sandbox] ignoring invalid MEOWCODE_SANDBOX: ";

/// `readSandboxSettingsFromEnv(env)`
pub fn read_sandbox_settings_from_env(
    env: &Map<String, Value>,
    platform: &str,
) -> EnvSettingsOutcome {
    let raw = env.get("MEOWCODE_SANDBOX").and_then(Value::as_str);
    // `!raw`：undefined 与空串都当没配。
    let Some(raw) = raw.filter(|value| !value.is_empty()) else {
        return EnvSettingsOutcome {
            settings: crate::types::default_sandbox_settings(),
            log_line: None,
        };
    };
    match serde_json::from_str::<Value>(raw) {
        Ok(parsed) => EnvSettingsOutcome {
            settings: normalize_sandbox_settings(Some(&parsed), platform),
            log_line: None,
        },
        Err(error) => EnvSettingsOutcome {
            settings: crate::types::default_sandbox_settings(),
            log_line: Some(format!("{INVALID_ENV_LOG_PREFIX}{error}")),
        },
    }
}

/// 进程级单例：exec 层在每条命令启动时读取，天然覆盖前台/侧边/后台/子 agent。
static CURRENT: Mutex<Option<SandboxSettings>> = Mutex::new(None);

fn with_current<R>(action: impl FnOnce(&mut SandboxSettings) -> R) -> R {
    let mut guard = CURRENT.lock().expect("沙箱设置单例锁未中毒");
    let settings = guard.get_or_insert_with(crate::types::default_sandbox_settings);
    action(settings)
}

/// `getSandboxSettings()`
pub fn get_sandbox_settings() -> SandboxSettings {
    with_current(|settings| settings.clone())
}

/// `setSandboxSettings(next)`
pub fn set_sandbox_settings(next: Option<&Value>, platform: &str) -> SandboxSettings {
    let normalized = normalize_sandbox_settings(next, platform);
    with_current(|settings| {
        *settings = normalized.clone();
    });
    normalized
}

/// `resetSandboxSettingsForTests()`
pub fn reset_sandbox_settings_for_tests() {
    with_current(|settings| *settings = crate::types::default_sandbox_settings());
}
