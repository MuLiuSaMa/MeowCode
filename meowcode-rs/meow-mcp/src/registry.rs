//! 动态工具注册表的抽象。
//!
//! `src/plugins/mcp.ts` 通过 `hasDynamicTool` / `registerDynamicTool` / `unregisterDynamicTool`
//! 往 `src/agent/tools.ts` 的全局表里插拔工具。Rust 侧没有那张全局表，这里把它抽成 trait：
//! `McpManager` 只依赖这三个动作，测试里换成内存实现就能离线跑。
//!
//! 刻意**没有**移植 `fitDynamicDefinition`（注册时按 token 上限改写描述）：它属于工具目录
//! 的渲染层，不影响 `statuses()` / 工具名 / 调用路由，且需要 token 估算器。

use std::sync::{Arc, Mutex};

use futures_util::future::BoxFuture;
use meow_providers::net::CancelToken;
use serde_json::{Map, Value};

use crate::content::ToolResult;

/// `ToolContract.sideEffects`
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SideEffects {
    None,
    Workspace,
    Network,
    System,
}

impl SideEffects {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Workspace => "workspace",
            Self::Network => "network",
            Self::System => "system",
        }
    }
}

/// 每工具契约（`src/agent/tool-contract.ts`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolContract {
    pub read_only: bool,
    /// 只有与 `read_only` 同时为 true 才允许并发
    pub parallel_safe: bool,
    pub side_effects: SideEffects,
    pub timeout_ms: Option<u64>,
}

impl ToolContract {
    /// 键序与 Node 的对象字面量一致：readOnly → parallelSafe → sideEffects → timeoutMs。
    pub fn to_value(&self) -> Value {
        let mut out = Map::new();
        out.insert("readOnly".to_owned(), Value::Bool(self.read_only));
        out.insert("parallelSafe".to_owned(), Value::Bool(self.parallel_safe));
        out.insert(
            "sideEffects".to_owned(),
            Value::String(self.side_effects.as_str().to_owned()),
        );
        if let Some(timeout) = self.timeout_ms {
            out.insert("timeoutMs".to_owned(), Value::from(timeout));
        }
        Value::Object(out)
    }
}

/// 动态工具的执行器：`(input, workspace, signal) → ToolResult`。
pub type ToolExecutor =
    Arc<dyn Fn(Value, String, Option<CancelToken>) -> BoxFuture<'static, ToolResult> + Send + Sync>;

/// 一次注册请求。
#[derive(Clone)]
pub struct DynamicTool {
    pub name: String,
    pub definition: Value,
    pub requires_approval: bool,
    pub contract: ToolContract,
    pub execute: ToolExecutor,
}

impl std::fmt::Debug for DynamicTool {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DynamicTool")
            .field("name", &self.name)
            .field("requires_approval", &self.requires_approval)
            .field("contract", &self.contract)
            .finish_non_exhaustive()
    }
}

/// 动态工具注册表。
pub trait ToolRegistry: Send + Sync {
    fn has(&self, name: &str) -> bool;
    /// `registerDynamicTool` 的 `{ ok, error }`：失败时返回 Node 的那句文案。
    fn register(&self, tool: DynamicTool) -> Result<(), String>;
    fn unregister(&self, name: &str);
    /// 当前已注册的名字（插入序），便于测试断言。
    fn names(&self) -> Vec<String>;
    /// `isDynamicToolRequiringApproval`
    fn requires_approval(&self, name: &str) -> Option<bool>;
}

/// 保留名 = 内置工具名 + `task` / `update_plan` / `admit` + `browser_` 前缀。
pub fn is_reserved_dynamic_tool_name(name: &str) -> bool {
    if name.starts_with("browser_") {
        return true;
    }
    if matches!(name, "task" | "update_plan" | "admit") {
        return true;
    }
    meow_tools::tool_names().contains(&name)
}

/// 内存实现：与 Node 的重名 / 保留名规则一致。
#[derive(Default)]
pub struct MemoryToolRegistry {
    tools: Mutex<Vec<DynamicTool>>,
}

impl MemoryToolRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// 已注册工具的定义（测试用）。
    pub fn definition_of(&self, name: &str) -> Option<Value> {
        let tools = self.tools.lock().expect("注册表未被毒化");
        tools
            .iter()
            .find(|tool| tool.name == name)
            .map(|tool| tool.definition.clone())
    }

    /// 已注册工具的契约（测试用）。
    pub fn contract_of(&self, name: &str) -> Option<ToolContract> {
        let tools = self.tools.lock().expect("注册表未被毒化");
        tools
            .iter()
            .find(|tool| tool.name == name)
            .map(|tool| tool.contract.clone())
    }
}

impl ToolRegistry for MemoryToolRegistry {
    fn has(&self, name: &str) -> bool {
        let tools = self.tools.lock().expect("注册表未被毒化");
        tools.iter().any(|tool| tool.name == name)
    }

    fn register(&self, tool: DynamicTool) -> Result<(), String> {
        if is_reserved_dynamic_tool_name(&tool.name) {
            return Err(format!("\"{}\" is a reserved tool name", tool.name));
        }
        let mut tools = self.tools.lock().expect("注册表未被毒化");
        if tools.iter().any(|existing| existing.name == tool.name) {
            return Err(format!("tool \"{}\" is already registered", tool.name));
        }
        tools.push(tool);
        Ok(())
    }

    fn unregister(&self, name: &str) {
        let mut tools = self.tools.lock().expect("注册表未被毒化");
        tools.retain(|tool| tool.name != name);
    }

    fn names(&self) -> Vec<String> {
        let tools = self.tools.lock().expect("注册表未被毒化");
        tools.iter().map(|tool| tool.name.clone()).collect()
    }

    fn requires_approval(&self, name: &str) -> Option<bool> {
        let tools = self.tools.lock().expect("注册表未被毒化");
        tools
            .iter()
            .find(|tool| tool.name == name)
            .map(|tool| tool.requires_approval)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn tool(name: &str) -> DynamicTool {
        DynamicTool {
            name: name.to_owned(),
            definition: Value::Null,
            requires_approval: false,
            contract: ToolContract {
                read_only: true,
                parallel_safe: true,
                side_effects: SideEffects::Network,
                timeout_ms: Some(60_000),
            },
            execute: Arc::new(|_input, _workspace, _signal| {
                Box::pin(async { ToolResult::ok("ok") })
            }),
        }
    }

    #[test]
    fn reserved_and_duplicate_names_fail_with_the_node_text() {
        let registry = MemoryToolRegistry::new();
        assert!(registry.register(tool("mcp__a__b")).is_ok());
        assert_eq!(
            registry.register(tool("mcp__a__b")).unwrap_err(),
            "tool \"mcp__a__b\" is already registered"
        );
        assert_eq!(
            registry.register(tool("read_file")).unwrap_err(),
            "\"read_file\" is a reserved tool name"
        );
        assert_eq!(
            registry.register(tool("browser_open")).unwrap_err(),
            "\"browser_open\" is a reserved tool name"
        );
        assert_eq!(
            registry.register(tool("admit")).unwrap_err(),
            "\"admit\" is a reserved tool name"
        );
    }

    #[test]
    fn unregister_removes_and_keeps_order_of_the_rest() {
        let registry = MemoryToolRegistry::new();
        registry.register(tool("a")).expect("注册 a");
        registry.register(tool("b")).expect("注册 b");
        registry.unregister("a");
        assert_eq!(registry.names(), vec!["b".to_owned()]);
        assert!(!registry.has("a"));
    }

    #[test]
    fn contract_serializes_with_the_node_key_order() {
        let contract = ToolContract {
            read_only: false,
            parallel_safe: false,
            side_effects: SideEffects::System,
            timeout_ms: Some(1000),
        };
        assert_eq!(
            serde_json::to_string(&contract.to_value()).expect("可序列化"),
            r#"{"readOnly":false,"parallelSafe":false,"sideEffects":"system","timeoutMs":1000}"#
        );
    }
}
