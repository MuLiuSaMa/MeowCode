//! 插件发现（↔ `src/plugins/loader.ts` 的 `discoverPlugins` / `resolveDirectoryEntry`）。
//!
//! 扫描**一层**：单文件（`.ts` / `.mts` / `.js` / `.mjs` / `.cjs`）与子目录（目录型插件）。
//! 目录型入口按 `plugin.json` 的 `main` → `index.*` → `package.json` 的 `main` 依次尝试。
//!
//! 同 id 冲突的处理沿用 Node 的 `SOURCE_RANK` 比较：只在新条目优先级**更低**时才把新
//! 条目放进 `shadowed`；优先级更高时**静默丢弃新条目**（这不是笔误——`loadPlugins` 的
//! 扫描顺序是 builtin → project → user，所以项目/用户插件撞上内置 id 时会被丢掉，
//! 与「project > user > builtin」的注释相反。契约用例 `discover.multi-root-builtin-first`
//! 钉住了这个真实行为）。

use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::js_json;
use crate::paths;
use crate::sort::compare_locale;

/// 支持的插件文件扩展名（小写比较）。
pub const PLUGIN_EXTENSIONS: [&str; 5] = [".ts", ".mts", ".js", ".mjs", ".cjs"];

/// 目录型插件的入口候选（按序尝试）。
pub const INDEX_CANDIDATES: [&str; 5] = [
    "index.ts",
    "index.mts",
    "index.js",
    "index.mjs",
    "index.cjs",
];

/// 插件来源；数字大的遮蔽数字小的。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum PluginSource {
    Builtin,
    User,
    Project,
}

impl PluginSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Builtin => "builtin",
            Self::User => "user",
            Self::Project => "project",
        }
    }

    /// `SOURCE_RANK`。
    pub fn rank(self) -> u8 {
        match self {
            Self::Project => 3,
            Self::User => 2,
            Self::Builtin => 1,
        }
    }
}

/// 一个发现根（↔ `DiscoveryRoot`）。
#[derive(Debug, Clone)]
pub struct DiscoveryRoot {
    pub dir: PathBuf,
    pub source: PluginSource,
}

impl DiscoveryRoot {
    pub fn new(dir: impl Into<PathBuf>, source: PluginSource) -> Self {
        Self {
            dir: dir.into(),
            source,
        }
    }
}

/// 发现结果里的一个插件（↔ `DiscoveredPlugin`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredPlugin {
    pub id: String,
    /// 入口文件（目录型是 `resolveDirectoryEntry` 选出的文件）。
    pub path: PathBuf,
    pub source: PluginSource,
    /// 目录型插件才可能是 `true`（只有这些才读 `plugin.json`）。
    pub directory: bool,
}

impl DiscoveredPlugin {
    /// 键序 = Node 对象字面量：`{ id, path, source, directory? }`。
    pub fn to_json(&self) -> serde_json::Value {
        let mut object = serde_json::Map::new();
        object.insert("id".to_owned(), self.id.clone().into());
        object.insert(
            "path".to_owned(),
            self.path.to_string_lossy().into_owned().into(),
        );
        object.insert("source".to_owned(), self.source.as_str().into());
        if self.directory {
            object.insert("directory".to_owned(), true.into());
        }
        serde_json::Value::Object(object)
    }
}

/// `discoverPlugins` 的返回值。
#[derive(Debug, Clone, Default)]
pub struct Discovery {
    pub plugins: Vec<DiscoveredPlugin>,
    pub shadowed: Vec<DiscoveredPlugin>,
}

impl Discovery {
    /// 键序 = `{ plugins, shadowed }`。
    pub fn to_json(&self) -> serde_json::Value {
        let mut object = serde_json::Map::new();
        object.insert(
            "plugins".to_owned(),
            serde_json::Value::Array(self.plugins.iter().map(DiscoveredPlugin::to_json).collect()),
        );
        object.insert(
            "shadowed".to_owned(),
            serde_json::Value::Array(
                self.shadowed
                    .iter()
                    .map(DiscoveredPlugin::to_json)
                    .collect(),
            ),
        );
        serde_json::Value::Object(object)
    }
}

/// `path.extname(name)`：只看最后一段；`.hidden` 这种点开头的文件名没有扩展名。
pub fn extension_of(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name);
    match base.rfind('.') {
        Some(0) | None => String::new(),
        Some(index) => base[index..].to_owned(),
    }
}

/// `\.(d\.ts|test\.tsx?|spec\.tsx?)$`（`i` 标志）。
pub fn is_ignored_plugin_file(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".d.ts")
        || lower.ends_with(".test.ts")
        || lower.ends_with(".test.tsx")
        || lower.ends_with(".spec.ts")
        || lower.ends_with(".spec.tsx")
}

fn read_json_file(path: &Path) -> Option<js_json::JsonValue> {
    let bytes = std::fs::read(path).ok()?;
    js_json::parse(&String::from_utf8_lossy(&bytes)).ok()
}

/// 目录型插件入口：`plugin.json` 的 `main` 优先，其次 `index.*`，
/// 再次 `package.json` 的 `main`；都不是返回 `None`。
pub fn resolve_directory_entry(dir: &Path) -> Option<PathBuf> {
    if let Some(main) = non_empty_main(read_json_file(&dir.join("plugin.json")).as_ref()) {
        let main_path = paths::resolve_from(dir, &main);
        if paths::is_inside(dir, &main_path) && paths::is_file(&main_path) {
            return Some(main_path);
        }
    }
    for name in INDEX_CANDIDATES {
        let candidate = dir.join(name);
        if paths::is_file(&candidate) {
            return Some(candidate);
        }
    }
    // Node 的这部分**不检查** isInside：package.json 的 main 可以把入口指到插件目录外。
    if let Some(main) = non_empty_main(read_json_file(&dir.join("package.json")).as_ref()) {
        let main_path = paths::resolve_from(dir, &main);
        if paths::is_file(&main_path) {
            return Some(main_path);
        }
    }
    None
}

/// `typeof parsed.main === "string" && parsed.main.length > 0`：只判空串，空白也算合法。
fn non_empty_main(parsed: Option<&js_json::JsonValue>) -> Option<String> {
    match parsed.and_then(|value| value.get("main")) {
        Some(js_json::JsonValue::String(main)) if !main.is_empty() => Some(main.clone()),
        _ => None,
    }
}

/// `fs.readdir(dir, { withFileTypes: true })` 的条目。Node 的 `Dirent.isFile()/isDirectory()`
/// 都不跟随符号链接，所以「其他类型」单独一类、直接跳过。
enum EntryKind {
    File,
    Directory,
    Other,
}

fn read_entries(dir: &Path) -> Option<Vec<(String, EntryKind)>> {
    let read_dir = std::fs::read_dir(dir).ok()?;
    let mut entries = Vec::new();
    for item in read_dir {
        let Ok(entry) = item else {
            return None;
        };
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        let kind = if file_type.is_dir() {
            EntryKind::Directory
        } else if file_type.is_file() {
            EntryKind::File
        } else {
            EntryKind::Other
        };
        entries.push((entry.file_name().to_string_lossy().into_owned(), kind));
    }
    Some(entries)
}

/// `discoverPlugins(roots)`。
pub fn discover_plugins(roots: &[DiscoveryRoot]) -> Discovery {
    let mut by_id: Vec<DiscoveredPlugin> = Vec::new();
    let mut shadowed: Vec<DiscoveredPlugin> = Vec::new();

    for root in roots {
        let Some(entries) = read_entries(&root.dir) else {
            continue; // 目录不存在 → 该来源无插件
        };
        for (name, kind) in entries {
            let discovered = match kind {
                EntryKind::Other => continue,
                EntryKind::Directory => {
                    let full = root.dir.join(&name);
                    let Some(entry_file) = resolve_directory_entry(&full) else {
                        continue;
                    };
                    DiscoveredPlugin {
                        id: name,
                        path: entry_file,
                        source: root.source,
                        directory: true,
                    }
                }
                EntryKind::File => {
                    let extension = extension_of(&name);
                    let lower = extension.to_ascii_lowercase();
                    if !PLUGIN_EXTENSIONS.contains(&lower.as_str()) || is_ignored_plugin_file(&name)
                    {
                        continue;
                    }
                    let id = name[..name.len() - extension.len()].to_owned();
                    DiscoveredPlugin {
                        id,
                        path: root.dir.join(&name),
                        source: root.source,
                        directory: false,
                    }
                }
            };

            match by_id.iter().find(|existing| existing.id == discovered.id) {
                None => by_id.push(discovered),
                Some(existing) => {
                    if existing.source.rank() > discovered.source.rank() {
                        shadowed.push(discovered);
                    }
                }
            }
        }
    }

    by_id.sort_by(|left, right| {
        right
            .source
            .rank()
            .cmp(&left.source.rank())
            .then_with(|| compare_locale(&left.id, &right.id))
    });
    Discovery {
        plugins: by_id,
        shadowed,
    }
}

/// `loadPlugins` 的三个根：builtin → project → user（顺序决定谁先登记）。
pub fn plugin_roots(workspace: &Path, home_dir: &Path, builtin_dir: &Path) -> [DiscoveryRoot; 3] {
    [
        DiscoveryRoot::new(builtin_dir, PluginSource::Builtin),
        DiscoveryRoot::new(
            workspace.join(".meowcode").join("plugins"),
            PluginSource::Project,
        ),
        DiscoveryRoot::new(
            home_dir.join(".meowcode").join("plugins"),
            PluginSource::User,
        ),
    ]
}

/// `builtinPluginsDir()`：`MEOWCODE_BUILTIN_PLUGINS_DIR`（未 trim）优先，
/// 否则 `loader` 同级的 `builtin/`。
pub fn builtin_plugins_dir(env_override: Option<&str>, loader_dir: &Path) -> PathBuf {
    match env_override {
        Some(value) if !value.is_empty() => PathBuf::from(value),
        _ => loader_dir.join("builtin"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extension_and_ignored_rules_match_the_loader() {
        assert_eq!(extension_of("single.ts"), ".ts");
        assert_eq!(extension_of(".hidden"), "");
        assert_eq!(extension_of("a/b/c.js"), ".js");
        assert!(is_ignored_plugin_file("types.d.ts"));
        assert!(is_ignored_plugin_file("foo.TEST.TSX"));
        assert!(!is_ignored_plugin_file("weird.test.mts"));
        assert!(!is_ignored_plugin_file("test.ts"));
    }

    #[test]
    fn rank_order_is_project_user_builtin() {
        assert!(PluginSource::Project.rank() > PluginSource::User.rank());
        assert!(PluginSource::User.rank() > PluginSource::Builtin.rank());
    }

    #[test]
    fn builtin_dir_prefers_the_environment_override() {
        let loader = Path::new("/app/dist/plugins");
        assert_eq!(
            builtin_plugins_dir(Some("/custom/builtin"), loader),
            PathBuf::from("/custom/builtin")
        );
        assert_eq!(
            builtin_plugins_dir(Some(""), loader),
            loader.join("builtin"),
            "Node 的 `||` 把空串当成没设置"
        );
        assert_eq!(builtin_plugins_dir(None, loader), loader.join("builtin"));
    }
}
