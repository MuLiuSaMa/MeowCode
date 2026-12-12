//! 只读加载：发现 + manifest 校验 + 启用状态 → 描述符（↔ `src/plugins/loader.ts` 的
//! `loadPlugins` 前半段）。
//!
//! 与 Node 的差异只有一处、且是定义使然：**不执行插件模块**。因此
//! `toolNames` / `commandNames` / `hookEvents` / 工厂异常这些运行期字段不会出现；
//! 描述符的其余字节（含键序）与 Node 一致。贡献归并在 [`crate::contrib`]。
//!
//! 未覆盖：内置插件的显示元数据（`builtin-meta.ts` 的 displayName / description /
//! iconUrl）与 `ui` 面板探测（`ui/index.html`、`ui/client.js` 的 `rev` 指纹）。

use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use crate::discover::{self, DiscoveredPlugin, PluginSource};
use crate::js_json;
use crate::manifest::{PluginManifest, read_plugin_manifest};
use crate::text::{header_meta_pick, slice_utf16};

/// 插件禁用清单：`MEOWCODE_PLUGINS={"disabled":[...]}`（↔ `readPluginsConfigFromEnv`）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PluginsConfig {
    /// 保留原值（不 trim）；只过滤非字符串与空白串。
    pub disabled: Vec<String>,
}

impl PluginsConfig {
    /// 解析失败 / 没有值 → 空清单（Node 只打一行日志）。
    pub fn parse(raw: Option<&str>) -> Self {
        let Some(raw) = raw.filter(|text| !text.is_empty()) else {
            return Self::default();
        };
        let Ok(parsed) = js_json::parse(raw) else {
            return Self::default();
        };
        let Some(values) = parsed
            .get("disabled")
            .and_then(js_json::JsonValue::as_array)
        else {
            return Self::default();
        };
        let disabled = values
            .iter()
            .filter_map(js_json::JsonValue::as_str)
            .filter(|value| !meow_store::js::trim_js(value).is_empty())
            .map(str::to_owned)
            .collect();
        Self { disabled }
    }

    /// 读进程环境里的 `MEOWCODE_PLUGINS`。
    pub fn from_env() -> Self {
        let raw = std::env::var("MEOWCODE_PLUGINS").ok();
        Self::parse(raw.as_deref())
    }
}

/// 一个描述符。字段按 Node 的**赋值顺序**装进有序 Map：`displayName` 出现的位置取决于
/// 它来自文件头还是 manifest（后者排在 `manifest` 之后），这是 `JSON.stringify` 的键序。
#[derive(Debug, Clone)]
pub struct PluginDescriptor {
    id: String,
    path: PathBuf,
    source: PluginSource,
    enabled: bool,
    error: Option<String>,
    manifest: Option<PluginManifest>,
    json: Value,
}

impl PluginDescriptor {
    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn source(&self) -> PluginSource {
        self.source
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    pub fn manifest(&self) -> Option<&PluginManifest> {
        self.manifest.as_ref()
    }

    pub fn display_name(&self) -> Option<&str> {
        self.json.get("displayName").and_then(Value::as_str)
    }

    pub fn description(&self) -> Option<&str> {
        self.json.get("description").and_then(Value::as_str)
    }

    pub fn version(&self) -> Option<&str> {
        self.json.get("version").and_then(Value::as_str)
    }

    pub fn ai_authored(&self) -> bool {
        self.json.get("aiAuthored").and_then(Value::as_bool) == Some(true)
    }

    /// 键序与内容即契约。
    pub fn to_json(&self) -> &Value {
        &self.json
    }
}

/// 读取 manifest 失败的记录（↔ `PluginLoadError`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginLoadError {
    /// 入口文件。
    pub path: PathBuf,
    pub error: String,
}

impl PluginLoadError {
    /// `{ path, error }`。
    pub fn to_json(&self) -> Value {
        let mut object = Map::new();
        object.insert(
            "path".to_owned(),
            self.path.to_string_lossy().into_owned().into(),
        );
        object.insert("error".to_owned(), self.error.clone().into());
        Value::Object(object)
    }
}

/// `loadPlugins` 的只读投影。
#[derive(Debug, Clone, Default)]
pub struct LoadedPlugins {
    pub descriptors: Vec<PluginDescriptor>,
    pub errors: Vec<PluginLoadError>,
}

impl LoadedPlugins {
    /// `{ descriptors, errors }`。
    pub fn to_json(&self) -> Value {
        let mut object = Map::new();
        object.insert(
            "descriptors".to_owned(),
            Value::Array(
                self.descriptors
                    .iter()
                    .map(|descriptor| descriptor.to_json().clone())
                    .collect(),
            ),
        );
        object.insert(
            "errors".to_owned(),
            Value::Array(self.errors.iter().map(PluginLoadError::to_json).collect()),
        );
        Value::Object(object)
    }
}

/// `loadPlugins` 的输入里与本层相关的部分。
#[derive(Debug, Clone)]
pub struct LoadOptions<'a> {
    pub workspace: &'a Path,
    pub home_dir: &'a Path,
    /// `MEOWCODE_BUILTIN_PLUGINS_DIR` 或 loader 同级 `builtin/` 的解析结果。
    pub builtin_dir: &'a Path,
    pub disabled: &'a [String],
}

struct HeaderMeta {
    name: Option<String>,
    description: Option<String>,
}

/// `readPluginHeaderMeta`：只读文件头（前 4096 个 UTF-16 码元）。
fn read_header_meta(file: &Path) -> HeaderMeta {
    let Ok(bytes) = std::fs::read(file) else {
        return HeaderMeta {
            name: None,
            description: None,
        };
    };
    let raw = String::from_utf8_lossy(&bytes);
    let head = slice_utf16(&raw, 4_096);
    HeaderMeta {
        name: header_meta_pick(&head, "name"),
        description: header_meta_pick(&head, "description"),
    }
}

/// `hasAiPluginMarker`：`<home>/.meowcode/.marketplace/ai-plugin-<id>.json`。
fn has_ai_plugin_marker(home_dir: &Path, id: &str) -> bool {
    home_dir
        .join(".meowcode")
        .join(".marketplace")
        .join(format!("ai-plugin-{id}.json"))
        .exists()
}

fn base_fields(item: &DiscoveredPlugin, enabled: bool) -> Map<String, Value> {
    let mut fields = Map::new();
    fields.insert("id".to_owned(), item.id.clone().into());
    fields.insert(
        "path".to_owned(),
        item.path.to_string_lossy().into_owned().into(),
    );
    fields.insert("source".to_owned(), item.source.as_str().into());
    fields.insert("enabled".to_owned(), enabled.into());
    fields
}

fn shadowed_descriptor(item: &DiscoveredPlugin) -> PluginDescriptor {
    let mut fields = base_fields(item, false);
    let shadower = if item.source == PluginSource::Builtin {
        "a user or project plugin"
    } else {
        "a project plugin"
    };
    let error = format!("shadowed by {shadower} with the same id");
    fields.insert("error".to_owned(), error.clone().into());
    PluginDescriptor {
        id: item.id.clone(),
        path: item.path.clone(),
        source: item.source,
        enabled: false,
        error: Some(error),
        manifest: None,
        json: Value::Object(fields),
    }
}

/// 发现 + 读 manifest + 组装描述符；不执行插件工厂。
pub fn load_plugins_readonly(options: &LoadOptions<'_>) -> LoadedPlugins {
    let roots = discover::plugin_roots(options.workspace, options.home_dir, options.builtin_dir);
    let discovery = discover::discover_plugins(&roots);

    let mut descriptors: Vec<PluginDescriptor> =
        discovery.shadowed.iter().map(shadowed_descriptor).collect();
    let mut errors: Vec<PluginLoadError> = Vec::new();

    for item in &discovery.plugins {
        let enabled = !options.disabled.iter().any(|id| id == &item.id);
        let mut fields = base_fields(item, enabled);

        let header = if item.source == PluginSource::Builtin {
            HeaderMeta {
                name: None,
                description: None,
            }
        } else {
            read_header_meta(&item.path)
        };
        if let Some(name) = &header.name {
            fields.insert("displayName".to_owned(), name.clone().into());
        }
        if let Some(description) = &header.description {
            fields.insert("description".to_owned(), description.clone().into());
        }
        if item.source != PluginSource::Builtin
            && let Some(dir) = item.path.parent()
            && let Some(icon_url) = meow_store::icon::plugin_icon_data_url(dir, &item.id)
        {
            // 市场安装的插件把图标放在入口文件旁（`<id>.icon.<ext>`）；内置图标由
            // meow-server 的 builtin_meta 另填，这里不重复。
            fields.insert("iconUrl".to_owned(), Value::String(icon_url));
        }

        let mut manifest: Option<PluginManifest> = None;
        if item.directory {
            match read_plugin_manifest(&item.path, &item.id) {
                Err(failure) => {
                    let message = failure.message;
                    fields.insert("error".to_owned(), message.clone().into());
                    errors.push(PluginLoadError {
                        path: item.path.clone(),
                        error: message.clone(),
                    });
                    descriptors.push(PluginDescriptor {
                        id: item.id.clone(),
                        path: item.path.clone(),
                        source: item.source,
                        enabled,
                        error: Some(message),
                        manifest: None,
                        json: Value::Object(fields),
                    });
                    continue;
                }
                Ok(read) => manifest = read,
            }
        }
        if let Some(read) = &manifest {
            fields.insert("version".to_owned(), read.version.clone().into());
            fields.insert(
                "manifest".to_owned(),
                serde_json::to_value(read).expect("manifest 只含可序列化字段"),
            );
            if let Some(name) = &read.name {
                // 已存在时 Map::insert 保留原位置（与 JS 重新赋值一致）
                fields.insert("displayName".to_owned(), name.clone().into());
            }
        }
        if item.source != PluginSource::Builtin && has_ai_plugin_marker(options.home_dir, &item.id)
        {
            fields.insert("aiAuthored".to_owned(), true.into());
        }

        descriptors.push(PluginDescriptor {
            id: item.id.clone(),
            path: item.path.clone(),
            source: item.source,
            enabled,
            error: None,
            manifest,
            json: Value::Object(fields),
        });
    }

    LoadedPlugins {
        descriptors,
        errors,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_filters_non_strings_and_blank_values() {
        let config = PluginsConfig::parse(Some(r#"{"disabled":["off"," ",5,null," keep "]}"#));
        assert_eq!(config.disabled, vec!["off".to_owned(), " keep ".to_owned()]);
    }

    #[test]
    fn config_is_empty_on_missing_or_broken_input() {
        assert_eq!(PluginsConfig::parse(None), PluginsConfig::default());
        assert_eq!(PluginsConfig::parse(Some("")), PluginsConfig::default());
        assert_eq!(PluginsConfig::parse(Some("{")), PluginsConfig::default());
        assert_eq!(PluginsConfig::parse(Some("null")), PluginsConfig::default());
        assert_eq!(
            PluginsConfig::parse(Some(r#"["off"]"#)),
            PluginsConfig::default()
        );
    }

    #[test]
    fn user_plugin_sidecar_icon_becomes_icon_url() {
        let root = std::env::temp_dir().join(format!("meow-plugin-icon-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let workspace = root.join("workspace");
        let home = root.join("home");
        let builtin = root.join("builtin");
        let plugins = home.join(".meowcode").join("plugins");
        std::fs::create_dir_all(&plugins).unwrap();
        std::fs::create_dir_all(&builtin).unwrap();
        std::fs::write(plugins.join("demo.ts"), "export default function () {}").unwrap();
        std::fs::write(plugins.join("demo.icon.svg"), "<svg/>").unwrap();

        let loaded = load_plugins_readonly(&LoadOptions {
            workspace: &workspace,
            home_dir: &home,
            builtin_dir: &builtin,
            disabled: &[],
        });
        let descriptor = loaded
            .descriptors
            .iter()
            .find(|descriptor| descriptor.id() == "demo")
            .expect("demo descriptor");
        let json = descriptor.to_json();
        assert_eq!(
            json.get("iconUrl").and_then(Value::as_str),
            Some("data:image/svg+xml;base64,PHN2Zy8+")
        );
        // 键序与 Node 一致：iconUrl 紧跟在 enabled / header 元数据之后
        let text = serde_json::to_string(json).unwrap();
        let enabled = text.find("\"enabled\":true").unwrap();
        let icon = text.find("\"iconUrl\"").unwrap();
        assert!(icon > enabled);
        let _ = std::fs::remove_dir_all(&root);
    }
}
