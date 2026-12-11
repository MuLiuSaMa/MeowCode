//! MeowCode 插件系统的**只读层**：目录发现、`plugin.json` 校验、启用状态、贡献归并。
//!
//! 对应 Node 的四个文件：
//! - `src/plugins/loader.ts` —— [`discover`]（`discoverPlugins` / `resolveDirectoryEntry`）、
//!   [`manifest`]（`readPluginManifest`）、[`load`]（`loadPlugins` 的发现与描述符部分）；
//! - `src/plugins/registry.ts` —— [`contrib`]（工具 / hook / 命令 / RPC 的归属与冲突）；
//! - `src/plugins/commands.ts` —— [`commands`]（markdown 命令发现与归并）；
//! - `src/plugins/skills.ts` —— [`skills`]（只做根顺序，发现本身在 `meow-store`）。
//!
//! # 不做什么
//!
//! - **不执行插件模块**：`toolNames` / `commandNames` / `hookEvents` / 工厂异常属于运行期，
//!   只读描述符里不会出现；插件代码的加载（jiti）与回滚仍由 Node 侧负责。
//! - **不写盘**：不安装、不卸载、不写 `plugin.json`、不写插件数据。
//! - **不做内置插件元数据与 UI 面板探测**：`builtin-meta.ts` 的显示名/图标与
//!   `ui/index.html`、`ui/client.js` 的 `rev` 指纹不在本层。
//!
//! # 契约
//!
//! `meowcode-rs/fixtures/plugin/` 的用例由 Node 真实实现录制
//! （`node scripts/rust-plugin-contract.mjs record`），`tests/contract.rs` 逐条重放。
//! 错误文案、字段集合与**键序**都是契约；`plugin.json` 的 JSON 解析错误复刻了 V8 的
//! 消息（见 [`js_json`]）。

pub mod commands;
pub mod contrib;
pub mod discover;
pub mod extensions;
pub mod install;
pub mod js_json;
pub mod load;
pub mod manifest;
pub mod paths;
pub mod skills;
pub mod sort;
pub mod text;

pub use commands::{
    CommandRoot, CommandSource, MarkdownCommand, command_roots, discover_markdown_commands,
    expand_command_template, merge_commands,
};
pub use contrib::{
    ContributionRegistry, PermissionDenied, PluginCommandInfo, RpcError, ToolAddResult,
};
pub use discover::{
    DiscoveredPlugin, Discovery, DiscoveryRoot, INDEX_CANDIDATES, PLUGIN_EXTENSIONS, PluginSource,
    builtin_plugins_dir, discover_plugins, extension_of, is_ignored_plugin_file, plugin_roots,
    resolve_directory_entry,
};
pub use extensions::{ExtensionHooks, ExtensionHost, PluginRefresh, iso_now};
pub use load::{
    LoadOptions, LoadedPlugins, PluginDescriptor, PluginLoadError, PluginsConfig,
    load_plugins_readonly,
};
pub use manifest::{
    ManifestError, PLUGIN_PERMISSIONS, PluginEngines, PluginManifest, PluginPermission,
    legacy_manifest, read_plugin_manifest,
};
pub use paths::{is_file, is_inside, normalize_path, resolve_from};
pub use skills::{discover_available_skills, skill_roots, skill_to_json};
