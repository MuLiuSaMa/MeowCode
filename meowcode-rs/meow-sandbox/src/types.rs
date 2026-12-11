//! `src/agent/sandbox/types.ts` 的常量与类型。
//!
//! 序列化键序与 Node 一致（`enabled / mode / writableRoots / allowTemp / grantTimeoutMs /
//! confirmDelete`），契约按 `JSON.stringify` 的原样字节比对。

use serde::{Deserialize, Serialize};

/// `SandboxMode`：runner 只会执行 `workspace-write`，`read-only` 是类型位上的占位。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SandboxMode {
    #[serde(rename = "off")]
    Off,
    #[serde(rename = "workspace-write")]
    WorkspaceWrite,
    #[serde(rename = "read-only")]
    ReadOnly,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxSettings {
    pub enabled: bool,
    /// 本轮只落可执行值；read-only 仅保留类型位，runner 会拒绝执行。
    pub mode: SandboxMode,
    /// 工作区之外的额外可写根（绝对路径）
    #[serde(rename = "writableRoots")]
    pub writable_roots: Vec<String>,
    #[serde(rename = "allowTemp")]
    pub allow_temp: bool,
    #[serde(rename = "grantTimeoutMs")]
    pub grant_timeout_ms: i64,
    /// 工作区写入模式下，删除命令是否需要人工确认（完全访问模式下跳过）
    #[serde(rename = "confirmDelete")]
    pub confirm_delete: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SandboxDenialKind {
    #[serde(rename = "write_denied")]
    WriteDenied,
    #[serde(rename = "delete_denied")]
    DeleteDenied,
    #[serde(rename = "unknown_denied")]
    UnknownDenied,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxDenial {
    pub kind: SandboxDenialKind,
    /// 命中的输出片段，≤400 字符（lossy 还原；含孤立代理时以 `evidence_utf16` 为准）
    pub evidence: String,
    #[serde(rename = "exitCode")]
    pub exit_code: Option<i64>,
    #[serde(rename = "writableRoots")]
    pub writable_roots: Vec<String>,
    /// 原始 UTF-16 码元：Node 的 `slice(0, 400)` 可能把代理对切半，`String` 装不下。
    #[serde(skip)]
    pub evidence_utf16: Vec<u16>,
}

pub const DEFAULT_SANDBOX_TIMEOUT_MS: i64 = 120_000;
pub const MIN_SANDBOX_TIMEOUT_MS: i64 = 10_000;
pub const MAX_SANDBOX_TIMEOUT_MS: i64 = 600_000;

pub fn default_sandbox_settings() -> SandboxSettings {
    SandboxSettings {
        enabled: false,
        mode: SandboxMode::WorkspaceWrite,
        writable_roots: Vec::new(),
        allow_temp: true,
        grant_timeout_ms: DEFAULT_SANDBOX_TIMEOUT_MS,
        confirm_delete: false,
    }
}

/// `types.ts` 里可序列化的导出常量（`types.constants` 契约用例按 `Object.keys().sort()` 录）。
pub fn constants_map() -> serde_json::Map<String, serde_json::Value> {
    let mut map = serde_json::Map::new();
    map.insert(
        "DEFAULT_SANDBOX_TIMEOUT_MS".to_string(),
        serde_json::json!(DEFAULT_SANDBOX_TIMEOUT_MS),
    );
    map.insert(
        "MAX_SANDBOX_TIMEOUT_MS".to_string(),
        serde_json::json!(MAX_SANDBOX_TIMEOUT_MS),
    );
    map.insert(
        "MIN_SANDBOX_TIMEOUT_MS".to_string(),
        serde_json::json!(MIN_SANDBOX_TIMEOUT_MS),
    );
    map
}
