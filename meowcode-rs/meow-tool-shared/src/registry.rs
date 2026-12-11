//! 动态工具注册表（对齐 `src/agent/tools.ts` 的 `dynamicTools` / `DynamicTool` 及其
//! 注册、注销、固定、延迟、裁剪、契约查询）。
//!
//! Node 侧是模块级单例（`const dynamicTools = new Map()`），Rust 侧做成显式的
//! [`DynamicToolRegistry`]：契约测试用同一个实例逐条重放录制流，生产里由 runtime 持有。
//!
//! 两条口径必须与 Node 一致，否则缓存前缀会整段失效：
//! - **按名字升序输出**（`[...keys].sort()`，UTF-16 码元序）：MCP server 并发 connect 的
//!   完成顺序不稳定，按注册顺序输出会让 tools 断点每次重连都失效；
//! - **注册即冻结**：只按该工具自身体积裁剪（原始定义 ≤ 上限则逐字保留），
//!   集合后续增长不会再改写它的定义字节。

use std::sync::Arc;

use meow_tool_core::{ToolContract, ToolSideEffects, builtin_tool_contract};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::jsutil::{collapse_js_whitespace, js_default_cmp, trim_end_js};
use crate::shape::definition_tokens;
use crate::tool_result::ToolResult;

/// 创作入口永远可见：延迟后模型会以为没有该能力，转而去翻源码。
pub const ALWAYS_VISIBLE_DYNAMIC_TOOLS: [&str; 3] =
    ["plugin_authoring_guide", "create_plugin", "create_skill"];

/// 单工具注册即冻结的体积上限：超出按档裁剪自身，之后集合增长不改写它。
pub const DYNAMIC_TOOL_MAX_TOKENS: f64 = 400.0;

/// 逐档收缩：（工具描述上限, 字段描述上限；0 = 删掉字段描述）。
pub const DYNAMIC_DESCRIPTION_LEVELS: [(f64, f64); 4] =
    [(240.0, 120.0), (120.0, 60.0), (80.0, 30.0), (40.0, 0.0)];

/// 已注销动态工具名的保留上限（超出淘汰最旧的）。
pub const RETIRED_NAME_CAP: usize = 256;

/// tool_search 命中后被固定展示的工具上限（FIFO 淘汰最旧）。
pub const PINNED_DYNAMIC_TOOL_MAX: usize = 8;

/// `toolDefinitions.map((d) => d.function.name)` —— 保留名就是这张表加 `admit`。
///
/// 刻意在源码里钉死而不是从 fixture 读：保留名是注册表的门禁，测试反过来断言
/// 这张表与 Node 的 `toolDefinitions` 一致（`scripts/rust-tool-shared-contract.mjs`
/// 录了 `constants.builtinToolNames`）。
pub const BUILTIN_TOOL_NAMES: [&str; 29] = [
    "list_dir",
    "read_file",
    "read_many",
    "read_video",
    "show_video",
    "glob",
    "grep",
    "web_search",
    "web_fetch",
    "run_code",
    "write_file",
    "edit_file",
    "multi_edit",
    "run_command",
    "task",
    "update_plan",
    "context_status",
    "diagnostics",
    "ask_user",
    "memory_read",
    "memory_write",
    "memory_delete",
    "session_search",
    "tool_search",
    "job",
    "git",
    "delete_file",
    "move_file",
    "apply_patch",
];

/// `admitToolDefinition` 的名字（不在 `toolDefinitions` 里，但同样保留）。
pub const ADMIT_TOOL_NAME: &str = "admit";

/// 动态工具的契约：与 `ToolContract` 同形，但 `timeoutMs` 必须是 f64 ——
/// MCP / 插件传来的 JSON 可以是 `30.5`，截成整数会改变 `timed out after 30.5ms` 这句文案。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DynamicContract {
    #[serde(rename = "readOnly")]
    pub read_only: bool,
    #[serde(rename = "parallelSafe")]
    pub parallel_safe: bool,
    /// 原样保留（MCP 的 sideEffects 未必是内置那四个枚举值）。
    #[serde(rename = "sideEffects")]
    pub side_effects: Value,
    #[serde(rename = "timeoutMs", skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub args: Option<Value>,
}

impl DynamicContract {
    /// 内置契约 → 动态契约（字段顺序与可选字段缺省都保持一致）。
    pub fn from_builtin(contract: &ToolContract) -> Self {
        Self {
            read_only: contract.read_only,
            parallel_safe: contract.parallel_safe,
            side_effects: serde_json::to_value(contract.side_effects)
                .unwrap_or(Value::String("none".to_owned())),
            timeout_ms: contract.timeout_ms.map(|value| value as f64),
            args: contract
                .args
                .as_ref()
                .and_then(|args| serde_json::to_value(args).ok()),
        }
    }

    /// 并发判定只认 `readOnly && parallelSafe`，折算回内置形状后走共享谓词。
    fn as_builtin(&self) -> ToolContract {
        ToolContract {
            read_only: self.read_only,
            parallel_safe: self.parallel_safe,
            side_effects: ToolSideEffects::None,
            timeout_ms: self.timeout_ms.map(|value| value.max(0.0) as u64),
            args: None,
        }
    }
}

/// `registerDynamicTool` 的返回值：`{ ok: true }` 或 `{ ok: false, error }`。
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RegisterOutcome {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// 动态工具的执行体（Node 的 `execute: (input, workspace, options) => Promise<ToolResult>`）。
pub type DynamicFuture<'a> = std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<ToolResult, crate::exec::Thrown>> + Send + 'a>,
>;

/// 动态工具执行体。`input` 用 `Option` 表达 `undefined`——`executeTool` 把 `null` / 缺省
/// 归一成 `{}` 给内置 switch，但**原样**把 `input` 交给动态工具。
pub trait DynamicExecutor: Send + Sync {
    fn execute<'a>(
        &'a self,
        input: Option<&'a Value>,
        workspace: &'a std::path::Path,
        options: crate::exec::ToolRunOptions,
    ) -> DynamicFuture<'a>;
}

/// `DynamicTool`。
#[derive(Clone)]
pub struct DynamicTool {
    /// `ToolDefinition`，保持 Node 的原样 JSON 形状（MCP schema 会带任意附加键）。
    pub definition: Value,
    /// true 则每次调用先走审批流（runtime 的 requiresApproval 判定会追加本项）。
    pub requires_approval: bool,
    /// 并发/只读/超时契约；缺省按「串行、有副作用」保守处理。
    pub contract: Option<DynamicContract>,
    pub executor: Arc<dyn DynamicExecutor>,
}

/// 动态工具注册表。字段顺序与 Node 的 `Map` / `Set` 插入序一致。
pub struct DynamicToolRegistry {
    tools: Vec<(String, Arc<DynamicTool>)>,
    /// 已注销动态工具名（MCP 断线 / 卸载）。会话快照仍保留其 schema，
    /// 模型再次调用时给明确原因，而不是含糊的 "Unknown tool"。
    retired: Vec<String>,
    deferred: Vec<String>,
    pinned: Vec<String>,
    rev: u64,
    cache: Option<(u64, Vec<Value>)>,
}

impl Default for DynamicToolRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl DynamicToolRegistry {
    pub fn new() -> Self {
        Self {
            tools: Vec::new(),
            retired: Vec::new(),
            deferred: Vec::new(),
            pinned: Vec::new(),
            rev: 0,
            cache: None,
        }
    }

    /// 保留名 = 内置工具名 + `browser_` 前缀 + `task` / `update_plan` / `admit`。
    pub fn is_reserved_dynamic_tool_name(name: &str) -> bool {
        BUILTIN_TOOL_NAMES.contains(&name)
            || name == ADMIT_TOOL_NAME
            || name.starts_with("browser_")
    }

    /// 注册动态工具；重名或保留名返回 `ok: false`。
    ///
    /// 裁剪阶段抛出的 `TypeError`（`parameters` / `function` 缺省）会作为 `Err` 冒出去，
    /// 此时注册表一个字节都没改 —— 与 Node 的「先 fit 再 set」顺序一致。
    pub fn register_dynamic_tool(
        &mut self,
        name: &str,
        tool: DynamicTool,
    ) -> Result<RegisterOutcome, String> {
        if Self::is_reserved_dynamic_tool_name(name) {
            return Ok(RegisterOutcome {
                ok: false,
                error: Some(format!("\"{name}\" is a reserved tool name")),
            });
        }
        if self.index_of(name).is_some() {
            return Ok(RegisterOutcome {
                ok: false,
                error: Some(format!("tool \"{name}\" is already registered")),
            });
        }
        let fitted = fit_dynamic_definition(&tool.definition, DYNAMIC_TOOL_MAX_TOKENS)?;
        let stored = Arc::new(DynamicTool {
            definition: fitted,
            ..tool
        });
        self.tools.push((name.to_owned(), stored));
        self.retired.retain(|entry| entry != name);
        self.rev += 1;
        self.cache = None;
        Ok(RegisterOutcome {
            ok: true,
            error: None,
        })
    }

    /// 注销动态工具；同步清固定表并记进 retired。
    pub fn unregister_dynamic_tool(&mut self, name: &str) {
        if let Some(index) = self.index_of(name) {
            self.tools.remove(index);
            self.unpin_dynamic_tool(name);
            self.rev += 1;
            self.cache = None;
            self.remember_retired(name);
        }
    }

    /// 工具契约查询：动态工具优先（MCP 的 readOnlyHint 等），否则回落到内置表。
    pub fn tool_contract_of(&self, name: &str) -> Option<DynamicContract> {
        self.get(name)
            .and_then(|tool| tool.contract.clone())
            .or_else(|| {
                builtin_tool_contract(name).map(|contract| DynamicContract::from_builtin(&contract))
            })
    }

    /// 并发资格：只有 `readOnly && parallelSafe` 的契约才允许进 agent-loop 的并发批。
    pub fn is_tool_parallel_safe(&self, name: &str) -> bool {
        let as_builtin = self
            .tool_contract_of(name)
            .as_ref()
            .map(DynamicContract::as_builtin);
        meow_tool_core::is_parallel_safe_contract(as_builtin.as_ref())
    }

    /// 把 tool_search 命中的延迟工具固定回可见区。返回 true 表示发生了实际提升。
    pub fn promote_dynamic_tool(&mut self, name: &str) -> bool {
        if self.index_of(name).is_none() {
            return false;
        }
        if self.pinned.iter().any(|entry| entry == name) {
            return false;
        }
        self.pinned.push(name.to_owned());
        if self.pinned.len() > PINNED_DYNAMIC_TOOL_MAX {
            self.pinned.remove(0);
        }
        self.rev += 1;
        self.cache = None;
        true
    }

    /// 当前被延迟展示的动态工具名（诊断 / tool_search 兜底列表用）。
    pub fn deferred_dynamic_tool_names(&self) -> Vec<String> {
        let mut names = self.deferred.clone();
        names.sort_by(|left, right| js_default_cmp(left, right));
        names
    }

    /// 动态工具定义：**按名字升序**输出，并套用单工具描述治理。
    ///
    /// 自动模式下其余 MCP/插件工具转入 deferred（仍在册、可调用，schema 不发）。
    ///
    /// `Err` 复刻 Node 在 `visible.some((def) => def.function.name === name)` 上的
    /// `TypeError`：某个已注册的定义的 `function` 缺省 / 为 null 时会抛。
    pub fn list_dynamic_tool_definitions(&mut self) -> Result<Vec<Value>, String> {
        if let Some((version, tools)) = &self.cache {
            if *version == self.rev {
                return Ok(tools.clone());
            }
        }
        let mut sorted: Vec<String> = self.tools.iter().map(|(name, _)| name.clone()).collect();
        sorted.sort_by(|left, right| js_default_cmp(left, right));
        let mut visible: Vec<Value> = Vec::new();
        for name in &sorted {
            let definition = self.get(name).map(|tool| tool.definition.clone());
            let Some(definition) = definition else {
                continue;
            };
            if ALWAYS_VISIBLE_DYNAMIC_TOOLS.contains(&name.as_str())
                || self.pinned.iter().any(|entry| entry == name)
            {
                visible.push(definition);
            } else if !self.deferred.iter().any(|entry| entry == name) {
                self.deferred.push(name.clone());
            }
        }
        // 清理：已卸载的、或已经进了可见区的（按 definition.function.name 判定，不是按 map 键）。
        // 逐条立即删——Node 是在 Set 迭代中 delete 当前项，抛错时已删的那些不回滚。
        for name in self.deferred.clone() {
            let stale = if self.index_of(&name).is_none() {
                true
            } else {
                let mut seen = false;
                for definition in &visible {
                    if definition_function_name(definition)? == Some(name.as_str()) {
                        seen = true;
                        break;
                    }
                }
                seen
            };
            if stale {
                self.deferred.retain(|entry| *entry != name);
            }
        }
        self.cache = Some((self.rev, visible.clone()));
        Ok(visible)
    }

    /// 动态工具注册表版本：runtime 用它判断是否需要重建原始工具表。
    pub fn dynamic_tools_version(&self) -> u64 {
        self.rev
    }

    pub fn has_dynamic_tool(&self, name: &str) -> bool {
        self.index_of(name).is_some()
    }

    pub fn is_dynamic_tool_requiring_approval(&self, name: &str) -> bool {
        self.get(name).is_some_and(|tool| tool.requires_approval)
    }

    /// 动态工具查询（分发骨架的第一优先级）。
    pub fn get(&self, name: &str) -> Option<Arc<DynamicTool>> {
        self.index_of(name).map(|index| self.tools[index].1.clone())
    }

    /// 是否命中 retired 名单（分发骨架的第二优先级）。
    pub fn is_retired(&self, name: &str) -> bool {
        self.retired.iter().any(|entry| entry == name)
    }

    /// 当前在册工具名（`tool_search` 兜底列表用，调用方自己排序）。
    pub fn tool_names(&self) -> Vec<String> {
        self.tools.iter().map(|(name, _)| name.clone()).collect()
    }

    /// 某个在册工具的原始描述（`tool_search` 打分用）。
    pub fn definition_of(&self, name: &str) -> Option<Value> {
        self.get(name).map(|tool| tool.definition.clone())
    }

    pub fn is_deferred(&self, name: &str) -> bool {
        self.deferred.iter().any(|entry| entry == name)
    }

    fn index_of(&self, name: &str) -> Option<usize> {
        self.tools.iter().position(|(key, _)| key == name)
    }

    /// 动态工具卸载时同步清固定表。
    fn unpin_dynamic_tool(&mut self, name: &str) {
        if let Some(index) = self.pinned.iter().position(|entry| entry == name) {
            self.pinned.remove(index);
        }
    }

    /// `rememberRetired`：超出上限淘汰最旧的（`Set` 的插入序）。
    fn remember_retired(&mut self, name: &str) {
        if !self.retired.iter().any(|entry| entry == name) {
            self.retired.push(name.to_owned());
        }
        if self.retired.len() > RETIRED_NAME_CAP {
            self.retired.remove(0);
        }
    }
}

/// `def.function.name` —— `function` 缺省 / null 时 Node 抛 `TypeError`。
fn definition_function_name(definition: &Value) -> Result<Option<&str>, String> {
    match definition.get("function") {
        None => Err("Cannot read properties of undefined (reading 'name')".to_owned()),
        Some(Value::Null) => Err("Cannot read properties of null (reading 'name')".to_owned()),
        Some(function) => Ok(function.get("name").and_then(Value::as_str)),
    }
}

/// 词边界裁剪；`max <= 0` 表示直接丢弃。
pub fn clip_description(text: &str, max: f64) -> String {
    if max <= 0.0 {
        return String::new();
    }
    let normalized = meow_store::js::trim_js(&collapse_js_whitespace(text)).to_owned();
    let units: Vec<u16> = normalized.encode_utf16().collect();
    if units.len() as f64 <= max {
        return normalized;
    }
    // `slice(0, Math.max(0, max - 2))`：长度按码元计，surrogate pair 可能被劈开（Node 亦然）。
    let head_len = meow_context::js::to_integer_or_infinity((max - 2.0).max(0.0))
        .max(0.0)
        .min(units.len() as f64) as usize;
    let head = &units[..head_len];
    let cut = head
        .iter()
        .rposition(|unit| *unit == 0x20)
        .map_or(-1.0, |index| index as f64);
    let chosen = if cut > max * 0.6 {
        &head[..cut as usize]
    } else {
        head
    };
    format!("{} …", trim_end_js(&String::from_utf16_lossy(chosen)))
}

/// 递归重写一个字段节点的描述（保留 type/enum/required 等一切结构）。
///
/// 只有「普通对象」会被重写：数组、null、标量原样返回（Node 的
/// `typeof node !== "object" || Array.isArray(node)` 短路）。
pub fn rewrite_property_descriptions(node: &Value, property_max: f64) -> Value {
    let Value::Object(source) = node else {
        return node.clone();
    };
    let mut out: Map<String, Value> = source.clone();
    if let Some(Value::String(description)) = source.get("description") {
        if property_max <= 0.0 {
            out.remove("description");
        } else {
            out.insert(
                "description".to_owned(),
                Value::String(clip_description(description, property_max)),
            );
        }
    }
    if let Some(Value::Object(properties)) = source.get("properties") {
        let mut nested = Map::new();
        for (name, child) in properties {
            nested.insert(
                name.clone(),
                rewrite_property_descriptions(child, property_max),
            );
        }
        out.insert("properties".to_owned(), Value::Object(nested));
    }
    // `source.items && typeof source.items === "object"`：null / 0 / "" 是假值（跳过），
    // 数组与对象是真值（递归进去，但递归对数组原样返回）。
    if let Some(items) = source.get("items") {
        if matches!(items, Value::Object(_) | Value::Array(_)) {
            out.insert(
                "items".to_owned(),
                rewrite_property_descriptions(items, property_max),
            );
        }
    }
    Value::Object(out)
}

/// 重写整个定义的工具描述与字段描述。
///
/// `parameters` 缺省 / `function` 缺省时 Node 抛 `TypeError`，这里以 `Err` 复刻
/// （`Err` 文本逐字取 V8 的措辞，契约里钉了）。
pub fn rewrite_definition_descriptions(
    definition: &Value,
    tool_max: f64,
    property_max: f64,
) -> Result<Value, String> {
    let Some(function) = definition.get("function") else {
        return Err("Cannot read properties of undefined (reading 'parameters')".to_owned());
    };
    if function.is_null() {
        return Err("Cannot read properties of null (reading 'parameters')".to_owned());
    }
    let parameters = function.get("parameters");
    let properties = parameters.and_then(|value| value.get("properties"));
    let mut next_properties = Map::new();
    if let Some(Value::Object(entries)) = properties {
        for (name, value) in entries {
            next_properties.insert(
                name.clone(),
                rewrite_property_descriptions(value, property_max),
            );
        }
    }
    let description = match function.get("description") {
        Some(Value::String(text)) => clip_description(text, tool_max),
        // `clipDescription(undefined, max)`：`max > 0` 时读 `.replace` 抛错；`max <= 0` 直接回空串。
        _ if tool_max <= 0.0 => String::new(),
        _ => return Err("Cannot read properties of undefined (reading 'replace')".to_owned()),
    };

    // `parameters` 缺省 → `parameters.properties` 抛错；这一步在对象字面量里最先求值。
    let Some(parameters) = parameters else {
        return Err("Cannot read properties of undefined (reading 'properties')".to_owned());
    };
    if parameters.is_null() {
        return Err("Cannot read properties of null (reading 'properties')".to_owned());
    }

    let mut next_parameters = Map::new();
    next_parameters.insert("type".to_owned(), Value::String("object".to_owned()));
    // `properties ? nextProperties : parameters.properties`：真值判断，`{}` 也是真值。
    let properties_value = match properties {
        Some(value) if meow_context::js::truthy(value) => Value::Object(next_properties),
        _ => parameters.get("properties").cloned().unwrap_or(Value::Null),
    };
    if !properties_value.is_null() {
        next_parameters.insert("properties".to_owned(), properties_value);
    }
    if let Some(required) = parameters.get("required") {
        if meow_context::js::truthy(required) {
            next_parameters.insert("required".to_owned(), required.clone());
        }
    }
    if let Some(additional) = parameters.get("additionalProperties") {
        next_parameters.insert("additionalProperties".to_owned(), additional.clone());
    }

    let mut next_function = match function {
        Value::Object(map) => map.clone(),
        // `{ ...5 }` 展开成空对象。
        _ => Map::new(),
    };
    next_function.insert("description".to_owned(), Value::String(description));
    next_function.insert("parameters".to_owned(), Value::Object(next_parameters));

    let mut out = match definition {
        Value::Object(map) => map.clone(),
        _ => Map::new(),
    };
    out.insert("function".to_owned(), Value::Object(next_function));
    Ok(Value::Object(out))
}

/// 注册即冻结：只按该工具自身体积裁剪（原始定义 ≤ 上限则逐字保留）。
pub fn fit_dynamic_definition(definition: &Value, cap_tokens: f64) -> Result<Value, String> {
    let mut current = definition.clone();
    for (tool_max, property_max) in DYNAMIC_DESCRIPTION_LEVELS {
        if definition_tokens(&current) <= cap_tokens {
            return Ok(current);
        }
        current = rewrite_definition_descriptions(&current, tool_max, property_max)?;
    }
    // 最后一档之后不再复查：Node 直接返回裁到最狠的那一版。
    Ok(current)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn executor() -> Arc<dyn DynamicExecutor> {
        struct Noop;
        impl DynamicExecutor for Noop {
            fn execute<'a>(
                &'a self,
                _input: Option<&'a Value>,
                _workspace: &'a std::path::Path,
                _options: crate::exec::ToolRunOptions,
            ) -> DynamicFuture<'a> {
                Box::pin(async { Ok(ToolResult::new("noop", true)) })
            }
        }
        Arc::new(Noop)
    }

    fn tool(definition: Value) -> DynamicTool {
        DynamicTool {
            definition,
            requires_approval: false,
            contract: None,
            executor: executor(),
        }
    }

    fn definition(name: &str, description: &str) -> Value {
        json!({
            "type": "function",
            "function": {
                "name": name,
                "description": description,
                "parameters": { "type": "object", "properties": {} }
            }
        })
    }

    #[test]
    fn reserved_names_are_rejected() {
        let mut registry = DynamicToolRegistry::new();
        for name in [
            "read_file",
            "task",
            "update_plan",
            "admit",
            "browser_x",
            "browser_",
        ] {
            let outcome = registry
                .register_dynamic_tool(name, tool(definition(name, "x")))
                .unwrap();
            assert!(!outcome.ok, "{name} 应被拒");
        }
        assert_eq!(registry.dynamic_tools_version(), 0);
    }

    #[test]
    fn duplicate_registration_is_rejected_and_version_unchanged() {
        let mut registry = DynamicToolRegistry::new();
        assert!(
            registry
                .register_dynamic_tool("a", tool(definition("a", "x")))
                .unwrap()
                .ok
        );
        let again = registry
            .register_dynamic_tool("a", tool(definition("a", "x")))
            .unwrap();
        assert_eq!(
            again.error.as_deref(),
            Some("tool \"a\" is already registered")
        );
        assert_eq!(registry.dynamic_tools_version(), 1);
    }

    #[test]
    fn clip_description_drops_everything_at_non_positive_max() {
        assert_eq!(clip_description("anything", 0.0), "");
        assert_eq!(clip_description("anything", -1.0), "");
        assert_eq!(clip_description("  a   b  ", 100.0), "a b");
        // 无空格：整段保留 + 省略号
        assert_eq!(
            clip_description(&"x".repeat(20), 10.0),
            format!("{} …", "x".repeat(8))
        );
        // 空格正好落在 0.6*max 上：`cut > max * 0.6` 为假，整段 head
        assert_eq!(clip_description("aaaaaa bbbb", 10.0), "aaaaaa b …");
        // 空格在 0.6*max 之后：裁到词边界
        assert_eq!(clip_description("aaaaaaa bbbb", 10.0), "aaaaaaa …");
        // 空格在 0.6*max 之前：整段 head
        assert_eq!(clip_description("ab cccccccc", 10.0), "ab ccccc …");
    }

    #[test]
    fn fit_keeps_small_definitions_verbatim() {
        let original = definition("tiny", "Tiny.");
        let fitted = fit_dynamic_definition(&original, DYNAMIC_TOOL_MAX_TOKENS).unwrap();
        assert_eq!(fitted, original);
    }

    #[test]
    fn fit_shrinks_until_it_fits() {
        let long = "alpha beta gamma delta epsilon ".repeat(80);
        let original = json!({
            "type": "function",
            "function": {
                "name": "big",
                "description": long,
                "parameters": {
                    "type": "object",
                    "properties": { "a": { "type": "string", "description": long } },
                    "required": ["a"],
                    "additionalProperties": false
                }
            }
        });
        let fitted = fit_dynamic_definition(&original, DYNAMIC_TOOL_MAX_TOKENS).unwrap();
        assert!(definition_tokens(&fitted) <= DYNAMIC_TOOL_MAX_TOKENS);
        // 键序：type / properties / required / additionalProperties
        let parameters = fitted["function"]["parameters"].as_object().unwrap();
        let keys: Vec<&str> = parameters.keys().map(String::as_str).collect();
        assert_eq!(
            keys,
            vec!["type", "properties", "required", "additionalProperties"]
        );
    }

    #[test]
    fn fit_reports_v8_type_errors() {
        let broken = json!({ "type": "function", "function": { "name": "x", "description": "y".repeat(4000) } });
        assert_eq!(
            fit_dynamic_definition(&broken, 100.0).unwrap_err(),
            "Cannot read properties of undefined (reading 'properties')"
        );
        let no_function = json!({ "type": "function" });
        assert_eq!(
            fit_dynamic_definition(&no_function, 0.0).unwrap_err(),
            "Cannot read properties of undefined (reading 'parameters')"
        );
    }

    #[test]
    fn promote_is_idempotent_and_capped() {
        let mut registry = DynamicToolRegistry::new();
        for index in 0..10 {
            let name = format!("t{index}");
            registry
                .register_dynamic_tool(&name, tool(definition(&name, "x")))
                .unwrap();
        }
        assert!(registry.promote_dynamic_tool("t0"));
        assert!(!registry.promote_dynamic_tool("t0"));
        assert!(!registry.promote_dynamic_tool("nope"));
        for index in 1..10 {
            assert!(registry.promote_dynamic_tool(&format!("t{index}")));
        }
        // 固定表只剩最后 8 个
        let visible = registry.list_dynamic_tool_definitions().unwrap();
        let names: Vec<&str> = visible
            .iter()
            .filter_map(|item| item["function"]["name"].as_str())
            .collect();
        assert_eq!(names, vec!["t2", "t3", "t4", "t5", "t6", "t7", "t8", "t9"]);
    }

    #[test]
    fn list_moves_unpinned_tools_into_deferred_and_cleans_up() {
        let mut registry = DynamicToolRegistry::new();
        registry
            .register_dynamic_tool("a", tool(definition("a", "x")))
            .unwrap();
        registry
            .register_dynamic_tool("b", tool(definition("b", "x")))
            .unwrap();
        assert!(registry.list_dynamic_tool_definitions().unwrap().is_empty());
        assert_eq!(registry.deferred_dynamic_tool_names(), vec!["a", "b"]);
        registry.unregister_dynamic_tool("a");
        assert!(registry.list_dynamic_tool_definitions().unwrap().is_empty());
        assert_eq!(registry.deferred_dynamic_tool_names(), vec!["b"]);
    }

    #[test]
    fn retired_names_are_capped_at_256() {
        let mut registry = DynamicToolRegistry::new();
        for index in 0..300 {
            let name = format!("r{index:03}");
            registry
                .register_dynamic_tool(&name, tool(definition(&name, "x")))
                .unwrap();
        }
        for index in 0..300 {
            registry.unregister_dynamic_tool(&format!("r{index:03}"));
        }
        assert!(registry.is_retired("r299"));
        assert!(!registry.is_retired("r000"));
    }
}
