//! `<插件目录>/plugin.json` 的读取与校验（↔ `src/plugins/loader.ts` 的 `readPluginManifest`）。
//!
//! 每个分支的**错误文案**都是契约的一部分：设置页直接把它显示成红字，Node 的
//! `loader.test.ts` 也按子串断言。校验顺序同样固定：apiVersion → id → version → name →
//! permissions → main → client（含文件存在性与 `ui` 权限）→ engines。
//!
//! 无 `plugin.json`（或读不到）返回 `None`：旧插件走权限全开的合成清单。

use std::fmt;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::js_json::{self, JsonValue};
use crate::paths;

/// `PLUGIN_PERMISSIONS` 的七项。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PluginPermission {
    Tools,
    Hooks,
    Commands,
    Storage,
    Rpc,
    Ui,
    Prompt,
}

/// manifest 里出现的顺序即声明顺序（去重后）。
pub const PLUGIN_PERMISSIONS: [PluginPermission; 7] = [
    PluginPermission::Tools,
    PluginPermission::Hooks,
    PluginPermission::Commands,
    PluginPermission::Storage,
    PluginPermission::Rpc,
    PluginPermission::Ui,
    PluginPermission::Prompt,
];

impl PluginPermission {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tools => "tools",
            Self::Hooks => "hooks",
            Self::Commands => "commands",
            Self::Storage => "storage",
            Self::Rpc => "rpc",
            Self::Ui => "ui",
            Self::Prompt => "prompt",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        PLUGIN_PERMISSIONS
            .into_iter()
            .find(|permission| permission.as_str() == name)
    }
}

/// `engines`：目前只认 `meowcode`。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginEngines {
    pub meowcode: String,
}

/// 解析后的清单。字段顺序 = Node 对象字面量的插入顺序（`JSON.stringify` 的键序）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginManifest {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub version: String,
    pub api_version: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub main: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client: Option<String>,
    pub permissions: Vec<PluginPermission>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub engines: Option<PluginEngines>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestError {
    pub message: String,
}

impl fmt::Display for ManifestError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for ManifestError {}

impl ManifestError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

fn error(message: &str) -> ManifestError {
    ManifestError::new(message)
}

/// `readPluginManifest(entryFile, expectedId)`。
///
/// - 读不到 `<dir>/plugin.json` → `Ok(None)`；
/// - 内容不合法 → `Err`，文案与 Node 逐字一致。
pub fn read_plugin_manifest(
    entry_file: &Path,
    expected_id: &str,
) -> Result<Option<PluginManifest>, ManifestError> {
    let dir = entry_file.parent().unwrap_or_else(|| Path::new(""));
    let manifest_path = dir.join("plugin.json");
    let Ok(bytes) = std::fs::read(&manifest_path) else {
        return Ok(None);
    };
    let raw = String::from_utf8_lossy(&bytes);
    let parsed = js_json::parse(&raw).map_err(|failure| {
        ManifestError::new(format!("plugin.json is not valid JSON: {failure}"))
    })?;
    if !parsed.is_object_like() {
        return Err(error("plugin.json must be a JSON object"));
    }

    if parsed.get("apiVersion").and_then(JsonValue::as_f64) != Some(2.0) {
        return Err(error("plugin.json apiVersion must be 2"));
    }
    match parsed.get("id").and_then(JsonValue::as_str) {
        Some(id) if id == expected_id => {}
        _ => {
            return Err(ManifestError::new(format!(
                "plugin.json id must match the plugin directory name \"{expected_id}\""
            )));
        }
    }
    let version = match parsed.get("version").and_then(JsonValue::as_str) {
        Some(version) if !meow_store::js::trim_js(version).is_empty() => version.to_owned(),
        _ => return Err(error("plugin.json version must be a non-empty string")),
    };
    let name = match parsed.get("name") {
        None => None,
        Some(JsonValue::String(name)) => Some(name.clone()),
        Some(_) => return Err(error("plugin.json name must be a string")),
    };

    let permission_values = match parsed.get("permissions") {
        Some(JsonValue::Array(values)) => values,
        _ => return Err(error("plugin.json permissions must be an array")),
    };
    let mut permissions: Vec<PluginPermission> = Vec::new();
    for value in permission_values {
        let permission = value
            .as_str()
            .and_then(PluginPermission::parse)
            .ok_or_else(|| {
                ManifestError::new(format!(
                    "plugin.json has an unknown permission: {}",
                    value.js_string()
                ))
            })?;
        if !permissions.contains(&permission) {
            permissions.push(permission);
        }
    }

    let main = match parsed.get("main") {
        None => None,
        Some(JsonValue::String(main)) => {
            if meow_store::js::trim_js(main).is_empty() {
                return Err(error("plugin.json main must be a non-empty string"));
            }
            let resolved = paths::resolve_from(dir, main);
            if !paths::is_inside(dir, &resolved) {
                return Err(error(
                    "plugin.json main must stay inside the plugin directory",
                ));
            }
            Some(main.clone())
        }
        Some(_) => return Err(error("plugin.json main must be a non-empty string")),
    };

    let client = match parsed.get("client") {
        None => {
            let fallback = dir.join("ui").join("client.js");
            paths::is_file(&fallback).then(|| "ui/client.js".to_owned())
        }
        Some(JsonValue::String(client)) => {
            if !valid_client_entry(client) {
                return Err(error(
                    "plugin.json client must be a .js/.mjs file under ui/",
                ));
            }
            let normalized = client.replace('\\', "/");
            // Node 用**原始**字符串做 path.resolve；反斜杠只在 Windows 上算分隔符。
            let resolved = paths::resolve_from(dir, client);
            if !paths::is_inside(dir, &resolved) {
                return Err(error(
                    "plugin.json client must stay inside the plugin directory",
                ));
            }
            if !paths::is_file(&resolved) {
                return Err(ManifestError::new(format!(
                    "plugin.json client file not found: {client}"
                )));
            }
            Some(normalized)
        }
        Some(_) => {
            return Err(error(
                "plugin.json client must be a .js/.mjs file under ui/",
            ));
        }
    };
    if client.is_some() && !permissions.contains(&PluginPermission::Ui) {
        return Err(error(
            "plugin.json declares a client entry but does not request the \"ui\" permission",
        ));
    }

    let engines = match parsed.get("engines") {
        Some(JsonValue::Object(fields)) => {
            let meowcode = fields
                .iter()
                .rev()
                .find(|(name, _)| name == "meowcode")
                .map(|(_, value)| value);
            match meowcode {
                None => None,
                Some(JsonValue::String(version)) => Some(PluginEngines {
                    meowcode: version.clone(),
                }),
                Some(_) => {
                    return Err(error("plugin.json engines.meowcode must be a string"));
                }
            }
        }
        _ => None,
    };

    Ok(Some(PluginManifest {
        id: expected_id.to_owned(),
        name,
        version,
        api_version: 2,
        main,
        client,
        permissions,
        engines,
    }))
}

/// `validClientEntry`：`ui/` 下的 `.js` / `.mjs`，且不含 `../`。
fn valid_client_entry(entry: &str) -> bool {
    let normalized = entry.replace('\\', "/");
    if !normalized.starts_with("ui/") || normalized.contains("../") {
        return false;
    }
    let lower = normalized.to_ascii_lowercase();
    lower.ends_with(".js") || lower.ends_with(".mjs")
}

/// 无 `plugin.json` 的旧插件：权限全开的合成清单（↔ `legacyManifest`）。
pub fn legacy_manifest(id: &str) -> PluginManifest {
    PluginManifest {
        id: id.to_owned(),
        name: None,
        version: "0.0.0".to_owned(),
        api_version: 2,
        main: None,
        client: None,
        permissions: PLUGIN_PERMISSIONS.to_vec(),
        engines: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "meow-plugin-manifest-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("ui")).unwrap();
        dir
    }

    fn write_manifest(dir: &Path, client: &str) {
        std::fs::write(dir.join("ui").join("client.js"), "return {};").unwrap();
        std::fs::write(
            dir.join("plugin.json"),
            format!(
                r#"{{"id":"demo","version":"1","apiVersion":2,"permissions":["ui"],"client":{}}}"#,
                serde_json::to_string(client).unwrap()
            ),
        )
        .unwrap();
    }

    #[test]
    fn legacy_manifest_grants_every_permission() {
        let manifest = legacy_manifest("old");
        assert_eq!(manifest.permissions, PLUGIN_PERMISSIONS.to_vec());
        assert_eq!(manifest.version, "0.0.0");
        assert_eq!(manifest.api_version, 2);
    }

    #[cfg(windows)]
    #[test]
    fn client_backslashes_are_separators_on_windows() {
        let dir = temp_dir("backslash-windows");
        write_manifest(&dir, r"ui\client.js");
        let manifest = read_plugin_manifest(&dir.join("index.ts"), "demo")
            .unwrap()
            .unwrap();
        assert_eq!(manifest.client.as_deref(), Some("ui/client.js"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(not(windows))]
    #[test]
    fn client_backslashes_are_literal_characters_on_unix() {
        let dir = temp_dir("backslash-unix");
        write_manifest(&dir, r"ui\client.js");
        let failure = read_plugin_manifest(&dir.join("index.ts"), "demo").unwrap_err();
        assert_eq!(
            failure.message,
            r"plugin.json client file not found: ui\client.js"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
