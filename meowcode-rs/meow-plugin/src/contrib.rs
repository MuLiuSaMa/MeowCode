//! 插件贡献的归并（↔ `src/plugins/registry.ts` 的 `PluginRegistry`）。
//!
//! 这一层不执行插件代码：插件工厂把「我要注册这个工具 / 命令 / hook / RPC」告诉
//! registry，registry 只维护归属、顺序与冲突结果。读操作（`toolNamesOf` /
//! `listCommands` / `hookEventsOf` / `listDescriptors`）的输出就是设置页与
//! `/plugins` 路由看到的字节。
//!
//! 与 Node 对齐的四个规则：
//! - **工具**：先查 `tools` 权限（失败是返回值，不抛错），再查保留名（内置工具名 +
//!   `task` / `update_plan` / `admit` + `browser_` 前缀），最后查全局重名；
//! - **命令**：全局先到先得（跨插件），后注册的返回 `false`；缺 `commands` 权限抛错；
//! - **hook**：按事件分桶、桶内按注册顺序追加；`hookEventsOf` 的顺序是**事件首次被注册**
//!   的顺序，不是插件内的注册顺序；
//! - **RPC**：键是 `(pluginId, method)`，同插件同方法重复抛错。
//!
//! `rollbackPlugin` 只摘除该插件的部分注册（hook 桶保留，可能变成空数组），
//! 与 Node 一致。

use std::fmt;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use meow_hooks::HookName;
use meow_tool_shared::DynamicToolRegistry;

use crate::discover::PluginSource;
use crate::manifest::{PluginManifest, PluginPermission};

/// 权限拒绝（↔ `PluginPermissionError`）：消息与 Node 逐字一致。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionDenied {
    pub plugin_id: String,
    pub permission: PluginPermission,
}

impl fmt::Display for PermissionDenied {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "plugin \"{}\" did not declare the \"{}\" permission",
            self.plugin_id,
            self.permission.as_str()
        )
    }
}

impl std::error::Error for PermissionDenied {}

/// RPC 注册失败：权限拒绝，或同插件重复注册。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RpcError {
    Permission(PermissionDenied),
    Duplicate { method: String },
}

impl fmt::Display for RpcError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Permission(denied) => denied.fmt(formatter),
            Self::Duplicate { method } => {
                write!(
                    formatter,
                    "RPC method \"{method}\" is already registered by this plugin"
                )
            }
        }
    }
}

impl std::error::Error for RpcError {}

/// `addTool` 的返回值（↔ `{ ok: boolean, error?: string }`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolAddResult {
    pub ok: bool,
    pub error: Option<String>,
}

impl ToolAddResult {
    fn added() -> Self {
        Self {
            ok: true,
            error: None,
        }
    }

    fn rejected(message: impl Into<String>) -> Self {
        Self {
            ok: false,
            error: Some(message.into()),
        }
    }

    /// 键序 = `{ ok, error? }`。
    pub fn to_json(&self) -> Value {
        let mut object = Map::new();
        object.insert("ok".to_owned(), self.ok.into());
        if let Some(error) = &self.error {
            object.insert("error".to_owned(), error.clone().into());
        }
        Value::Object(object)
    }
}

/// 一条插件的命令声明（↔ `PluginCommandInfo`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginCommandInfo {
    pub name: String,
    pub description: Option<String>,
    /// `plugin:<id>`。
    pub source: String,
}

impl PluginCommandInfo {
    /// 键序 = `{ name, description?, source }`。
    pub fn to_json(&self) -> Value {
        let mut object = Map::new();
        object.insert("name".to_owned(), self.name.clone().into());
        if let Some(description) = &self.description {
            object.insert("description".to_owned(), description.clone().into());
        }
        object.insert("source".to_owned(), self.source.clone().into());
        Value::Object(object)
    }
}

#[derive(Debug)]
struct PluginMeta {
    source: PluginSource,
    path: PathBuf,
    manifest: Option<PluginManifest>,
}

#[derive(Debug)]
struct ToolOwner {
    name: String,
    plugin_id: String,
}

#[derive(Debug)]
struct HookBucket {
    event: HookName,
    handlers: Vec<String>,
}

#[derive(Debug)]
struct CommandEntry {
    name: String,
    description: Option<String>,
    plugin_id: String,
}

#[derive(Debug)]
struct RpcEntry {
    plugin_id: String,
    method: String,
}

/// 进程内唯一插件查询入口的只读投影。
#[derive(Debug, Default)]
pub struct ContributionRegistry {
    plugins: Vec<(String, PluginMeta)>,
    tools: Vec<ToolOwner>,
    hooks: Vec<HookBucket>,
    commands: Vec<CommandEntry>,
    rpc: Vec<RpcEntry>,
}

impl ContributionRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// 注册前登记插件元数据；同一 id 覆盖元数据但保留原位置（`Map.set` 语义）。
    pub fn add_plugin(
        &mut self,
        id: &str,
        source: PluginSource,
        path: &Path,
        manifest: Option<PluginManifest>,
    ) {
        let meta = PluginMeta {
            source,
            path: path.to_path_buf(),
            manifest,
        };
        if let Some((_, existing)) = self.plugins.iter_mut().find(|(name, _)| name == id) {
            *existing = meta;
        } else {
            self.plugins.push((id.to_owned(), meta));
        }
    }

    pub fn manifest_of(&self, plugin_id: &str) -> Option<&PluginManifest> {
        self.plugins
            .iter()
            .find(|(id, _)| id == plugin_id)
            .and_then(|(_, meta)| meta.manifest.as_ref())
    }

    /// 该插件是否声明了某项能力；无 manifest 的旧插件视为全开；未登记的插件也全开
    /// （Node 的 `this.plugins.get(id)?.manifest` 在 undefined 时同样放行）。
    pub fn permits(&self, plugin_id: &str, permission: PluginPermission) -> bool {
        match self
            .plugins
            .iter()
            .find(|(id, _)| id == plugin_id)
            .and_then(|(_, meta)| meta.manifest.as_ref())
        {
            None => true,
            Some(manifest) => manifest.permissions.contains(&permission),
        }
    }

    // ---- 工具 ----

    /// `addTool`：权限失败也是返回值（Node 的 API 门面只记一条 warn）。
    pub fn add_tool(&mut self, plugin_id: &str, name: &str) -> ToolAddResult {
        if !self.permits(plugin_id, PluginPermission::Tools) {
            return ToolAddResult::rejected("plugin did not declare the \"tools\" permission");
        }
        if DynamicToolRegistry::is_reserved_dynamic_tool_name(name) {
            return ToolAddResult::rejected(format!("\"{name}\" is a reserved tool name"));
        }
        if self.tools.iter().any(|owner| owner.name == name) {
            return ToolAddResult::rejected(format!("tool \"{name}\" is already registered"));
        }
        self.tools.push(ToolOwner {
            name: name.to_owned(),
            plugin_id: plugin_id.to_owned(),
        });
        ToolAddResult::added()
    }

    /// `toolNamesOf`：全局工具表（`Map`）的插入顺序。
    pub fn tool_names_of(&self, plugin_id: &str) -> Vec<String> {
        self.tools
            .iter()
            .filter(|owner| owner.plugin_id == plugin_id)
            .map(|owner| owner.name.clone())
            .collect()
    }

    // ---- hook ----

    /// `addHook`：缺权限抛错；否则追加到事件桶的末尾。
    pub fn add_hook(&mut self, plugin_id: &str, event: HookName) -> Result<(), PermissionDenied> {
        self.require(plugin_id, PluginPermission::Hooks)?;
        match self.hooks.iter_mut().find(|bucket| bucket.event == event) {
            Some(bucket) => bucket.handlers.push(plugin_id.to_owned()),
            None => self.hooks.push(HookBucket {
                event,
                handlers: vec![plugin_id.to_owned()],
            }),
        }
        Ok(())
    }

    /// `getHookHandlers`：桶内插件 id（注册顺序）。
    pub fn hook_handlers(&self, event: HookName) -> Vec<String> {
        self.hooks
            .iter()
            .find(|bucket| bucket.event == event)
            .map(|bucket| bucket.handlers.clone())
            .unwrap_or_default()
    }

    /// `hookEventsOf`：事件**首次注册**的顺序。
    pub fn hook_events_of(&self, plugin_id: &str) -> Vec<String> {
        self.hooks
            .iter()
            .filter(|bucket| bucket.handlers.iter().any(|id| id == plugin_id))
            .map(|bucket| bucket.event.as_str().to_owned())
            .collect()
    }

    // ---- 命令 ----

    /// `addCommand`：全局先到先得；缺权限抛错。
    pub fn add_command(
        &mut self,
        plugin_id: &str,
        name: &str,
        description: Option<&str>,
    ) -> Result<bool, PermissionDenied> {
        self.require(plugin_id, PluginPermission::Commands)?;
        if self.commands.iter().any(|command| command.name == name) {
            return Ok(false);
        }
        self.commands.push(CommandEntry {
            name: name.to_owned(),
            description: description.map(str::to_owned),
            plugin_id: plugin_id.to_owned(),
        });
        Ok(true)
    }

    /// `listCommands`：所有插件命令的注册顺序，来源 `plugin:<id>`。
    pub fn list_commands(&self) -> Vec<PluginCommandInfo> {
        self.commands
            .iter()
            .map(|command| PluginCommandInfo {
                name: command.name.clone(),
                description: command.description.clone(),
                source: format!("plugin:{}", command.plugin_id),
            })
            .collect()
    }

    // ---- RPC ----

    /// `addRpc`：缺权限抛错；`(pluginId, method)` 重复抛错。
    pub fn add_rpc(&mut self, plugin_id: &str, method: &str) -> Result<(), RpcError> {
        self.require(plugin_id, PluginPermission::Rpc)
            .map_err(RpcError::Permission)?;
        if self
            .rpc
            .iter()
            .any(|entry| entry.plugin_id == plugin_id && entry.method == method)
        {
            return Err(RpcError::Duplicate {
                method: method.to_owned(),
            });
        }
        self.rpc.push(RpcEntry {
            plugin_id: plugin_id.to_owned(),
            method: method.to_owned(),
        });
        Ok(())
    }

    /// `rpcMethodsOf`：键在 Map 里的插入顺序（跨插件交错）。
    pub fn rpc_methods_of(&self, plugin_id: &str) -> Vec<String> {
        self.rpc
            .iter()
            .filter(|entry| entry.plugin_id == plugin_id)
            .map(|entry| entry.method.clone())
            .collect()
    }

    // ---- 回滚 / 查询 ----

    /// `rollbackPlugin`：只摘该插件的注册；hook 的空桶保留。
    pub fn rollback_plugin(&mut self, plugin_id: &str) {
        self.tools.retain(|owner| owner.plugin_id != plugin_id);
        for bucket in &mut self.hooks {
            bucket.handlers.retain(|id| id != plugin_id);
        }
        self.commands
            .retain(|command| command.plugin_id != plugin_id);
        self.rpc.retain(|entry| entry.plugin_id != plugin_id);
    }

    /// `unregisterAll`：清空一切（含插件表）。
    pub fn unregister_all(&mut self) {
        self.plugins.clear();
        self.tools.clear();
        self.hooks.clear();
        self.commands.clear();
        self.rpc.clear();
    }

    /// `listDescriptors`：`{ id, path, source, enabled: true, version?, manifest?, toolNames?,
    /// commandNames?, hookEvents? }`，顺序是插件登记顺序。
    pub fn list_descriptors(&self) -> Vec<Value> {
        self.plugins
            .iter()
            .map(|(id, meta)| {
                let mut fields = Map::new();
                fields.insert("id".to_owned(), id.clone().into());
                fields.insert(
                    "path".to_owned(),
                    meta.path.to_string_lossy().into_owned().into(),
                );
                fields.insert("source".to_owned(), meta.source.as_str().into());
                fields.insert("enabled".to_owned(), true.into());
                if let Some(manifest) = &meta.manifest {
                    fields.insert("version".to_owned(), manifest.version.clone().into());
                    fields.insert(
                        "manifest".to_owned(),
                        serde_json::to_value(manifest).expect("manifest 只含可序列化字段"),
                    );
                }
                let tool_names = self.tool_names_of(id);
                if !tool_names.is_empty() {
                    fields.insert(
                        "toolNames".to_owned(),
                        Value::Array(tool_names.into_iter().map(Value::from).collect()),
                    );
                }
                let command_names: Vec<String> = self
                    .commands
                    .iter()
                    .filter(|command| &command.plugin_id == id)
                    .map(|command| command.name.clone())
                    .collect();
                if !command_names.is_empty() {
                    fields.insert(
                        "commandNames".to_owned(),
                        Value::Array(command_names.into_iter().map(Value::from).collect()),
                    );
                }
                let hook_events = self.hook_events_of(id);
                if !hook_events.is_empty() {
                    fields.insert(
                        "hookEvents".to_owned(),
                        Value::Array(hook_events.into_iter().map(Value::from).collect()),
                    );
                }
                Value::Object(fields)
            })
            .collect()
    }

    fn require(
        &self,
        plugin_id: &str,
        permission: PluginPermission,
    ) -> Result<(), PermissionDenied> {
        if self.permits(plugin_id, permission) {
            Ok(())
        } else {
            Err(PermissionDenied {
                plugin_id: plugin_id.to_owned(),
                permission,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest(permissions: &[PluginPermission]) -> PluginManifest {
        PluginManifest {
            id: "p1".to_owned(),
            name: None,
            version: "1.0.0".to_owned(),
            api_version: 2,
            main: None,
            client: None,
            permissions: permissions.to_vec(),
            engines: None,
        }
    }

    #[test]
    fn tools_check_permission_then_reserved_then_duplicate() {
        let mut registry = ContributionRegistry::new();
        registry.add_plugin("p1", PluginSource::User, Path::new("/p1"), None);
        registry.add_plugin(
            "p2",
            PluginSource::User,
            Path::new("/p2"),
            Some(manifest(&[])),
        );
        assert_eq!(
            registry.add_tool("p2", "x").error.as_deref(),
            Some("plugin did not declare the \"tools\" permission")
        );
        assert_eq!(
            registry.add_tool("p1", "read_file").error.as_deref(),
            Some("\"read_file\" is a reserved tool name")
        );
        assert!(registry.add_tool("p1", "x").ok);
        assert_eq!(
            registry.add_tool("p1", "x").error.as_deref(),
            Some("tool \"x\" is already registered")
        );
    }

    #[test]
    fn hook_events_keep_first_registration_order() {
        let mut registry = ContributionRegistry::new();
        registry.add_plugin("p1", PluginSource::User, Path::new("/p1"), None);
        registry.add_plugin("p2", PluginSource::User, Path::new("/p2"), None);
        registry.add_hook("p1", HookName::ToolCall).unwrap();
        registry.add_hook("p2", HookName::ToolCall).unwrap();
        registry.add_hook("p2", HookName::TurnEnd).unwrap();
        registry.add_hook("p1", HookName::SessionStart).unwrap();
        assert_eq!(registry.hook_handlers(HookName::ToolCall), ["p1", "p2"]);
        assert_eq!(
            registry.hook_events_of("p1"),
            ["tool_call", "session_start"]
        );
        assert_eq!(registry.hook_events_of("p2"), ["tool_call", "turn_end"]);
        registry.rollback_plugin("p1");
        assert_eq!(registry.hook_handlers(HookName::ToolCall), ["p2"]);
        assert_eq!(
            registry.hook_events_of("p2"),
            ["tool_call", "turn_end"],
            "空桶不删除，事件顺序不变"
        );
    }

    #[test]
    fn commands_are_first_wins_across_plugins() {
        let mut registry = ContributionRegistry::new();
        registry.add_plugin("p1", PluginSource::User, Path::new("/p1"), None);
        registry.add_plugin("p2", PluginSource::User, Path::new("/p2"), None);
        assert_eq!(
            registry.add_command("p1", "deploy", Some("Deploy")),
            Ok(true)
        );
        assert_eq!(registry.add_command("p2", "deploy", None), Ok(false));
        assert_eq!(registry.list_commands().len(), 1);
        assert_eq!(registry.list_commands()[0].source, "plugin:p1");
    }
}
