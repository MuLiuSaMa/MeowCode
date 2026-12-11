//! meow-tools：MeowCode 的工具注册表（Rust 侧，只含**定义**）。
//!
//! 对齐 `src/agent/tools.ts` 的 `toolDefinitions`：29 个工具的 `name` / `description` /
//! `parameters`（JSON Schema）。执行器不在这里——本 crate 只负责「发给模型的工具目录」
//! 这一段必须稳定的字节。
//!
//! # 契约（逐字节）
//!
//! - Node 导出（唯一事实来源）：`node scripts/rust-tools-contract.mjs record`
//!   → `meowcode-rs/fixtures/tools/tool-definitions.json`（`JSON.stringify` 原样，无结尾换行）；
//! - Rust 侧：[`tool_definitions`] 返回 `serde_json::Value`（workspace 开了 `preserve_order`，
//!   键序即书写序）；`tests/definitions.rs` 把序列化结果与录制串逐字节比对，失败时报首个
//!   差异的字节/字符位置与前后文；
//! - 为什么要逐字节：工具目录会进每次模型请求，任何键序、空格或标点变化都会让缓存前缀失效。
//!
//! # 动态字段（留给调用方）
//!
//! 29 条定义里唯一随环境变化的是 `run_command`（见 `src/agent/exec/shell-guidance.ts`）：
//!
//! - `run_command.description` 来自 `runCommandToolDescription()`：Windows 是 PowerShell 版；
//!   非 Windows 是 POSIX 版，且文案里的 shell 名来自 `defaultShellLabel()`（读
//!   `MEOWCODE_SHELL` / `$SHELL` 与可执行文件探测）；
//! - `run_command.parameters.properties.command.description`：Windows 为
//!   `"PowerShell command."`，其余平台为 `"Shell command."`。
//!
//! 本 crate 落的是录制平台（win32）的形状：平台无关的静态部分全部落地，POSIX 变体留给
//! 调用方按 Node 的 `runCommandToolDescription()` 替换上述两个字段（或等执行器批次迁移
//! shell 解析后一并提供）。`task.agent_type.enum` 看似动态，实际来自静态常量
//! `DEFAULT_AGENT_TYPES`，已逐项落在此处。
//!
//! MCP / 插件工具是运行时注册的（`dynamicTools`），不在这份静态注册表里；治理准入工具
//! `admit`（`admitToolDefinition`）同样按需动态注册，也不属于 `toolDefinitions`。

pub mod ask;
mod definitions;

use std::sync::OnceLock;

use serde_json::Value;

/// 静态实例：只构建一次，返回时 clone（`Value` 的 Map/Array 保留插入序）。
fn registry() -> &'static Value {
    static REGISTRY: OnceLock<Value> = OnceLock::new();
    REGISTRY.get_or_init(definitions::build)
}

/// 与 Node `toolDefinitions` 相同的 JSON 结构：
/// `[{ type: "function", function: { name, description, parameters } }]`。
pub fn tool_definitions() -> Value {
    registry().clone()
}

/// 工具名，顺序与 Node `toolDefinitions` 一致。
pub fn tool_names() -> Vec<&'static str> {
    static NAMES: OnceLock<Vec<&'static str>> = OnceLock::new();
    NAMES
        .get_or_init(|| {
            registry()
                .as_array()
                .expect("tool definitions are a JSON array")
                .iter()
                .map(|definition| {
                    definition["function"]["name"]
                        .as_str()
                        .expect("every tool definition has function.name")
                })
                .collect()
        })
        .clone()
}
