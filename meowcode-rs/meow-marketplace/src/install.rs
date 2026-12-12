//! 市场的写操作：安装、卸载、手动导入、MCP 保存 / 启停 / 本地删除。
//!
//! 对应 `src/server/marketplace.ts` 的 `install` / `uninstall` / `manualImport` /
//! `manualMcpSave` / `manualMcpToggle` / `mcpRemoveLocal`，以及
//! `marketplace-community.ts` / `marketplace-thirdparty.ts` 的 `install`。
//!
//! 三个来源各有一个入口：
//! - [`OfficialStore`] —— 官方 bundles（读索引 + 复制到 `~/.meowcode`）；
//! - [`CommunityInstaller`] —— GitCode 收录仓库（按树下载 + 官方同款标记）；
//! - [`ThirdPartyInstaller`] —— ClawHub / SkillHub（按文件清单下载 + sha256 校验 + 整体 rename）。
//!
//! 写完要通知 Node 重载插件系统，走 `meow_server::hooks::notify(HookKind::PluginsChanged)`
//! ——本 crate 不依赖 meow-server，由路由层发帧。
//!
//! # 与 Node 对齐的硬约束
//!
//! 1. **键序是契约**：`{ ...config, mcpServers: servers }` 与标记文件的字段顺序必须逐字一致
//!    （`serde_json` 开了 `preserve_order`，这里一律用 `Map`/`Value` 搬运）。
//! 2. **`writeJsonAtomic` 写紧凑 JSON、没有结尾换行**（`JSON.stringify(value)`），走同目录
//!    tmp + rename。
//! 3. **`readJsonFile` 对缺失回 `undefined`、对损坏抛错**——两处在 `install` / `uninstall`
//!    里都不 catch，损坏的 `mcp.json` 会变成 500 `marketplace_failed`。
//! 4. **官方/社区安装的是「官方同款标记」**（`<type>-<id>.json`），社区多一个 `version` 字段，
//!    官方卸载会忽略它；第三方只装 skill，标记里的 `source` 沿用已有值。
//! 5. **HTTP 只走 `meow-providers::net`**：社区用 `Client::fetch_with_retry`（`attempts: 1`，
//!    自己的重试阶梯盖在上面），第三方用 `net::Transport`（15s 预算覆盖头与正文）。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::StreamExt;
use serde::Serialize;
use serde_json::{Map, Value};

use super::community::{CachedBlob, CommunityItem, CommunityOptions};
use super::marketplace::{
    Context, Error, ErrorCode, MarketItemType, Result, assert_safe_id_community,
    assert_safe_id_official, collapse_js_whitespace, encode_uri_component, install_target,
    is_safe_id, js_string, js_truthy, marker_file, posix_basename, posix_dirname, posix_normalize,
    read_json_file, read_user_mcp, utf16_prefix,
};
use super::thirdparty::{
    MarketplaceErrorCode, Source, ThirdPartyError, ThirdPartyOptions,
    assert_safe_id as assert_safe_thirdparty_id,
};
use meow_providers::net::{Client, HttpRequest, NetError, RetryOptions, Transport, TransportError};

use meow_store::icon;
use meow_store::js::trim_js;

// ---------------------------------------------------------------------------
// 结果类型（键序即响应体）
// ---------------------------------------------------------------------------

/// `{ id, type, overwritten }`
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct InstallResult {
    pub id: String,
    #[serde(rename = "type")]
    pub item_type: &'static str,
    pub overwritten: bool,
}

/// `{ id, type }`
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ManualImportResult {
    pub id: String,
    #[serde(rename = "type")]
    pub item_type: &'static str,
}

/// `{ id, overwritten }`
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ManualMcpSaveResult {
    pub id: String,
    pub overwritten: bool,
}

/// `{ id, enabled }`
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ManualMcpToggleResult {
    pub id: String,
    pub enabled: bool,
}

// ---------------------------------------------------------------------------
// 常量
// ---------------------------------------------------------------------------

/// 插件单文件扩展名（对齐 loader 的发现规则）。
const PLUGIN_EXTS: [&str; 5] = [".ts", ".mts", ".js", ".mjs", ".cjs"];
/// 插件目录导入时认可的入口（`index.*` 或 `package.json`）。
const PLUGIN_INDEX_NAMES: [&str; 5] = [
    "index.ts",
    "index.mts",
    "index.js",
    "index.mjs",
    "index.cjs",
];

// ---------------------------------------------------------------------------
// JS 语义小工具
// ---------------------------------------------------------------------------

fn io_error(error: std::io::Error) -> Error {
    Error::Other(error.to_string())
}

fn now_iso() -> String {
    super::community::current_iso()
}

/// `fs.access`：存在即真。
fn exists(path: &Path) -> bool {
    std::fs::metadata(path).is_ok()
}

/// `fs.rm(target, { recursive: true, force: true })`：目录递归删、文件单删，缺失不算错。
fn remove_path(path: &Path) {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => {
            let _ = std::fs::remove_dir_all(path);
        }
        Ok(_) => {
            let _ = std::fs::remove_file(path);
        }
        Err(_) => {}
    }
}

/// `{ ...value }`：对象原样克隆，数组 / 字符串按下标摊成键，其余摊成空对象。
fn js_spread(value: Option<&Value>) -> Map<String, Value> {
    let mut out = Map::new();
    match value {
        Some(Value::Object(map)) => {
            for (key, item) in map {
                out.insert(key.clone(), item.clone());
            }
        }
        Some(Value::Array(items)) => {
            for (index, item) in items.iter().enumerate() {
                out.insert(index.to_string(), item.clone());
            }
        }
        Some(Value::String(text)) => {
            for (index, unit) in text.encode_utf16().enumerate() {
                out.insert(
                    index.to_string(),
                    Value::String(String::from_utf16_lossy(&[unit])),
                );
            }
        }
        _ => {}
    }
    out
}

/// `{ ...config.mcpServers }`
fn servers_of(config: &Value) -> Map<String, Value> {
    js_spread(config.get("mcpServers"))
}

/// `{ ...config, mcpServers: servers }`：`mcpServers` 已存在则原位换值，否则追加在末尾。
fn with_servers(config: &Value, servers: Map<String, Value>) -> Value {
    let mut out = js_spread(Some(config));
    out.insert("mcpServers".to_owned(), Value::Object(servers));
    Value::Object(out)
}

/// 标记里 `source: item.source`：`JSON.stringify` 会省略 `undefined`，但保留 `null`。
fn optional_field(item: &Value, key: &str) -> Option<Value> {
    item.get(key).cloned()
}

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// `writeTextAtomic`：同目录 tmp + rename；父目录不存在时先建。
fn write_text_atomic(path: &Path, text: &str) -> std::io::Result<()> {
    let directory = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        _ => PathBuf::from("."),
    };
    std::fs::create_dir_all(&directory)?;
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_owned());
    let tmp = directory.join(format!(
        "{name}.{}.{}.tmp",
        std::process::id(),
        TMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::write(&tmp, text)?;
    match std::fs::rename(&tmp, path) {
        Ok(()) => Ok(()),
        Err(error) => {
            let _ = std::fs::remove_file(&tmp);
            Err(error)
        }
    }
}

/// `writeJsonAtomic(file, value)`：紧凑 JSON（无空格、无结尾换行）。
pub fn write_json_atomic(path: &Path, value: &Value) -> std::io::Result<()> {
    let text =
        serde_json::to_string(value).map_err(|error| std::io::Error::other(error.to_string()))?;
    write_text_atomic(path, &text)
}

/// `fs.cp(src, dst, { recursive: true, filter? })`：符号链接按链接复制（`dereference: false`）。
fn copy_recursive(
    source: &Path,
    target: &Path,
    filter: Option<&dyn Fn(&Path) -> bool>,
) -> std::io::Result<()> {
    if let Some(filter) = filter
        && !filter(source)
    {
        return Ok(());
    }
    let link_meta = std::fs::symlink_metadata(source)?;
    if link_meta.file_type().is_symlink() {
        let link_target = std::fs::read_link(source)?;
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        remove_path(target);
        let points_to_dir = std::fs::metadata(source)
            .map(|meta| meta.is_dir())
            .unwrap_or(false);
        #[cfg(windows)]
        {
            if points_to_dir {
                std::os::windows::fs::symlink_dir(&link_target, target)?;
            } else {
                std::os::windows::fs::symlink_file(&link_target, target)?;
            }
        }
        #[cfg(unix)]
        {
            let _ = points_to_dir;
            std::os::unix::fs::symlink(&link_target, target)?;
        }
        return Ok(());
    }
    if link_meta.is_dir() {
        std::fs::create_dir_all(target)?;
        for entry in std::fs::read_dir(source)? {
            let entry = entry?;
            copy_recursive(&entry.path(), &target.join(entry.file_name()), filter)?;
        }
        return Ok(());
    }
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::copy(source, target)?;
    Ok(())
}

// ---- path.resolve / basename / dirname ------------------------------------

fn split_path(input: &str) -> (String, bool, &str) {
    let bytes = input.as_bytes();
    if bytes.len() >= 2 && bytes[1] == b':' && (bytes[0] as char).is_ascii_alphabetic() {
        let prefix = input[..2].to_owned();
        let rest = &input[2..];
        if rest.starts_with('\\') || rest.starts_with('/') {
            (prefix, true, &rest[1..])
        } else {
            (prefix, false, rest)
        }
    } else if let Some(rest) = input.strip_prefix("\\\\") {
        (String::new(), true, rest)
    } else if input.starts_with('\\') || input.starts_with('/') {
        (String::new(), true, &input[1..])
    } else {
        (String::new(), false, input)
    }
}

fn push_part(parts: &mut Vec<String>, part: &str) {
    match part {
        "" | "." => {}
        ".." => {
            parts.pop();
        }
        other => parts.push(other.to_owned()),
    }
}

/// `path.resolve(input)`：相对路径按当前工作目录展开，`.` / `..` 纯词法消解（不碰磁盘）。
pub fn resolve_path(input: &str) -> PathBuf {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    resolve_from(&cwd, input)
}

/// `path.resolve(cwd, input)`（契约测试用固定 cwd，生产路径走 [`resolve_path`]）。
pub fn resolve_from(cwd: &Path, input: &str) -> PathBuf {
    let separator = std::path::MAIN_SEPARATOR;
    let (prefix, rooted, rest) = split_path(input);
    let mut parts: Vec<String> = Vec::new();
    let mut root: String;
    if prefix.is_empty() && !rooted {
        let cwd_text = cwd.to_string_lossy().into_owned();
        let (cwd_prefix, cwd_rooted, cwd_rest) = split_path(&cwd_text);
        root = cwd_prefix;
        if cwd_rooted {
            root.push(separator);
        }
        for part in cwd_rest.split(['/', '\\']) {
            push_part(&mut parts, part);
        }
    } else {
        root = prefix;
        if rooted {
            root.push(separator);
        }
    }
    for part in rest.split(['/', '\\']) {
        push_part(&mut parts, part);
    }
    if !root.is_empty()
        && !root.ends_with(separator)
        && !root.ends_with('/')
        && !root.ends_with('\\')
    {
        root.push(separator);
    }
    root.push_str(&parts.join(&separator.to_string()));
    PathBuf::from(root)
}

/// `path.basename(path)`
fn basename(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// `path.dirname(path)`
fn dirname(path: &Path) -> PathBuf {
    path.parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
}

// ---------------------------------------------------------------------------
// 官方市场
// ---------------------------------------------------------------------------

/// 官方市场写入口：bundles 只读，安装目标固定在 `~/.meowcode/{skills,plugins,mcp.json}`。
#[derive(Debug, Clone)]
pub struct OfficialStore {
    bundles_dir: Option<PathBuf>,
}

impl OfficialStore {
    pub fn new(bundles_dir: Option<PathBuf>) -> Self {
        Self { bundles_dir }
    }

    /// `loadIndex()`：没有 bundles、索引缺失或损坏、`items` 不是数组——都回空表。
    fn load_index(&self) -> Vec<Value> {
        let Some(dir) = &self.bundles_dir else {
            return Vec::new();
        };
        let Ok(Some(index)) = read_json_file(&dir.join("index.json")) else {
            return Vec::new();
        };
        index
            .get("items")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    }

    /// `isInstalled`：mcp 看 `mcp.json` 里有没有这个键，其余看安装目标在不在。
    fn is_installed(&self, item: &Value, ctx: &Context) -> Result<bool> {
        let item_type = item.get("type").and_then(Value::as_str);
        if item_type == Some("mcp") {
            let config = read_user_mcp(ctx)?;
            let key = js_string(item.get("id"));
            return Ok(config
                .get("mcpServers")
                .and_then(|servers| servers.get(&key))
                .is_some_and(js_truthy));
        }
        let id = js_string(item.get("id"));
        if !is_safe_id(&id) {
            return Ok(false);
        }
        Ok(exists(&install_target(item_type, &id, ctx)))
    }

    fn find_item(&self, id: &str, item_type: MarketItemType) -> Option<Value> {
        self.load_index().into_iter().find(|entry| {
            entry.get("id").and_then(Value::as_str) == Some(id)
                && entry.get("type").and_then(Value::as_str) == Some(item_type.as_str())
        })
    }

    /// `install`（默认覆盖）；skill 生效无需重启，plugin / mcp 由路由层发钩子帧。
    pub fn install(
        &self,
        id: &str,
        item_type: MarketItemType,
        ctx: &Context,
    ) -> Result<InstallResult> {
        assert_safe_id_official(id)?;
        let Some(item) = self.find_item(id, item_type) else {
            return Err(Error::marketplace(
                ErrorCode::NotFound,
                format!("marketplace item not found: {}/{id}", item_type.as_str()),
            ));
        };
        let target = install_target(Some(item_type.as_str()), id, ctx);
        let overwritten = self.is_installed(&item, ctx)?;
        let bundles = self.bundles_dir.as_ref().ok_or_else(|| {
            Error::Other(
                "The \"path\" argument must be of type string. Received undefined".to_owned(),
            )
        })?;
        let entry = bundles.join(js_string(item.get("entry")));

        match item_type {
            MarketItemType::Skill => {
                remove_path(&target);
                copy_recursive(&entry, &target, None).map_err(io_error)?;
            }
            MarketItemType::Plugin => {
                if let Some(parent) = target.parent() {
                    std::fs::create_dir_all(parent).map_err(io_error)?;
                }
                // 同 id 的社区插件可能留过图标 sidecar；官方安装覆盖后不能再沿用
                icon::clear_plugin_icon(&ctx.meow_root().join("plugins"), id);
                std::fs::copy(&entry, &target).map_err(io_error)?;
            }
            MarketItemType::Mcp => {
                let bundle = read_json_file(&entry).map_err(Error::Other)?;
                // `!bundle?.server || typeof bundle.server !== "object"`：数组也算 object
                let server = match bundle.as_ref().and_then(|value| value.get("server")) {
                    Some(value @ (Value::Object(_) | Value::Array(_))) => value.clone(),
                    _ => {
                        return Err(Error::marketplace(
                            ErrorCode::NotFound,
                            format!("marketplace mcp entry malformed: {id}"),
                        ));
                    }
                };
                let config = read_user_mcp(ctx)?;
                let mut servers = servers_of(&config);
                servers.insert(id.to_owned(), server);
                if let Some(parent) = target.parent() {
                    std::fs::create_dir_all(parent).map_err(io_error)?;
                }
                write_json_atomic(&target, &with_servers(&config, servers)).map_err(io_error)?;
            }
        }

        let file = marker_file(item_type.as_str(), id, ctx);
        if let Some(parent) = file.parent() {
            std::fs::create_dir_all(parent).map_err(io_error)?;
        }
        let mut marker = Map::new();
        marker.insert("id".to_owned(), Value::String(id.to_owned()));
        marker.insert(
            "type".to_owned(),
            Value::String(item_type.as_str().to_owned()),
        );
        if let Some(source) = optional_field(&item, "source") {
            marker.insert("source".to_owned(), source);
        }
        marker.insert("installedAt".to_owned(), Value::String(now_iso()));
        write_json_atomic(&file, &Value::Object(marker)).map_err(io_error)?;

        Ok(InstallResult {
            id: id.to_owned(),
            item_type: item_type.as_str(),
            overwritten,
        })
    }

    /// `readManualMarker`：`marker && marker.target !== undefined`。
    fn read_manual_marker(
        &self,
        item_type: &str,
        id: &str,
        ctx: &Context,
    ) -> Result<Option<Value>> {
        let file = ctx
            .meow_root()
            .join(".marketplace")
            .join(format!("manual-{item_type}-{id}.json"));
        let marker = read_json_file(&file).map_err(Error::Other)?;
        Ok(marker.filter(|value| js_truthy(value) && value.get("target").is_some()))
    }

    /// `uninstall`：删带市场标记或手动标记的安装物（用户手工放置的无标记内容不动）。
    pub fn uninstall(&self, id: &str, item_type: MarketItemType, ctx: &Context) -> Result<()> {
        assert_safe_id_official(id)?;
        let type_name = item_type.as_str();
        let marker = read_json_file(&marker_file(type_name, id, ctx))
            .map_err(Error::Other)?
            .filter(js_truthy);
        let manual = if marker.is_some() {
            None
        } else {
            self.read_manual_marker(type_name, id, ctx)?
        };
        if marker.is_none() && manual.is_none() {
            return Err(Error::marketplace(
                ErrorCode::NotManaged,
                format!("{type_name}/{id} is not managed by the marketplace"),
            ));
        }

        let root = ctx.meow_root();
        if item_type == MarketItemType::Mcp {
            let config = read_user_mcp(ctx)?;
            let mut servers = servers_of(&config);
            servers.remove(id);
            write_json_atomic(&root.join("mcp.json"), &with_servers(&config, servers))
                .map_err(io_error)?;
        } else if let Some(target_text) = manual
            .as_ref()
            .and_then(|marker| marker.get("target"))
            .filter(|target| js_truthy(target))
            .map(|target| js_string(Some(target)))
        {
            let resolved = resolve_from(&root, &target_text);
            let root_text = root.to_string_lossy().into_owned();
            let separator = std::path::MAIN_SEPARATOR;
            let prefix = format!("{root_text}{separator}");
            if !resolved.to_string_lossy().starts_with(&prefix) {
                return Err(Error::marketplace(
                    ErrorCode::InvalidId,
                    format!("unsafe manual target: {target_text}"),
                ));
            }
            remove_path(&resolved);
        } else {
            remove_path(&install_target(Some(type_name), id, ctx));
            if item_type == MarketItemType::Plugin {
                icon::clear_plugin_icon(&root.join("plugins"), id);
            }
        }

        remove_path(&marker_file(type_name, id, ctx));
        remove_path(
            &root
                .join(".marketplace")
                .join(format!("manual-{type_name}-{id}.json")),
        );
        Ok(())
    }

    /// `manualImport`：skill = 含 `SKILL.md` 的目录（或 `SKILL.md` 文件本身），
    /// plugin = 单文件或含 `index.*` / `package.json` 的一层目录。
    pub fn manual_import(
        &self,
        item_type: MarketItemType,
        source_path: &str,
        ctx: &Context,
    ) -> Result<ManualImportResult> {
        let root = ctx.meow_root();
        let resolved = resolve_path(source_path);
        let Ok(stat) = std::fs::metadata(&resolved) else {
            return Err(Error::marketplace(
                ErrorCode::InvalidInput,
                format!("source path does not exist: {}", resolved.display()),
            ));
        };

        let id: String;
        let target_relative: String;
        // Node 把复制包成 `copy` 闭包、冲突检查全部通过之后才调用：拒绝时盘上不能留下半个目录。
        let plan: CopyPlan;
        match item_type {
            MarketItemType::Skill => {
                let dir = if stat.is_dir() {
                    Some(resolved.clone())
                } else if basename(&resolved).to_lowercase() == "skill.md" {
                    Some(dirname(&resolved))
                } else {
                    None
                };
                let Some(dir) = dir else {
                    return Err(Error::marketplace(
                        ErrorCode::InvalidInput,
                        "skill import expects a directory with SKILL.md (or the SKILL.md file)",
                    ));
                };
                if !exists(&dir.join("SKILL.md")) {
                    return Err(Error::marketplace(
                        ErrorCode::InvalidInput,
                        "SKILL.md not found in the selected directory",
                    ));
                }
                id = basename(&dir);
                target_relative = join_relative(&["skills", id.as_str()]);
                plan = CopyPlan::Recursive {
                    source: dir,
                    skip_node_modules_and_git: false,
                };
            }
            MarketItemType::Plugin if stat.is_dir() => {
                let mut files: Vec<String> = Vec::new();
                for entry in std::fs::read_dir(&resolved).map_err(io_error)? {
                    let entry = entry.map_err(io_error)?;
                    files.push(entry.file_name().to_string_lossy().into_owned());
                }
                let has_index = files
                    .iter()
                    .any(|file| PLUGIN_INDEX_NAMES.contains(&file.to_lowercase().as_str()));
                if !has_index && !files.iter().any(|file| file == "package.json") {
                    return Err(Error::marketplace(
                        ErrorCode::InvalidInput,
                        "plugin directory needs index.* or package.json",
                    ));
                }
                id = basename(&resolved);
                target_relative = join_relative(&["plugins", id.as_str()]);
                plan = CopyPlan::Recursive {
                    source: resolved.clone(),
                    // node_modules / .git 不拷：体积大，依赖由用户自己在 ~/.meowcode/plugins 下管理
                    skip_node_modules_and_git: true,
                };
            }
            MarketItemType::Plugin => {
                let resolved_text = resolved.to_string_lossy().into_owned();
                let ext = super::marketplace::extname(&resolved_text).to_lowercase();
                if !PLUGIN_EXTS.contains(&ext.as_str()) {
                    return Err(Error::marketplace(
                        ErrorCode::InvalidInput,
                        format!(
                            "plugin file extension must be one of {}",
                            PLUGIN_EXTS.join("/")
                        ),
                    ));
                }
                let original_ext = super::marketplace::extname(&resolved_text);
                id = basename(&resolved)
                    .strip_suffix(original_ext)
                    .map(str::to_owned)
                    .unwrap_or_else(|| basename(&resolved));
                target_relative = join_relative(&["plugins", &format!("{id}{ext}")]);
                plan = CopyPlan::File {
                    source: resolved.clone(),
                };
            }
            MarketItemType::Mcp => {
                return Err(Error::marketplace(
                    ErrorCode::InvalidInput,
                    "type (skill|plugin) and path are required",
                ));
            }
        }

        assert_safe_id_official(&id)?;
        let marker = read_json_file(&marker_file(item_type.as_str(), &id, ctx))
            .map_err(Error::Other)?
            .filter(js_truthy);
        if marker.is_some() {
            return Err(Error::marketplace(
                ErrorCode::Conflict,
                format!(
                    "{}/{} is already installed from the marketplace",
                    item_type.as_str(),
                    id
                ),
            ));
        }
        if self
            .read_manual_marker(item_type.as_str(), &id, ctx)?
            .is_some()
        {
            return Err(Error::marketplace(
                ErrorCode::Conflict,
                format!("{}/{} is already in mine", item_type.as_str(), id),
            ));
        }
        let target = root.join(&target_relative);
        if exists(&target) {
            return Err(Error::marketplace(
                ErrorCode::Conflict,
                format!(
                    "~/.meowcode already has {}",
                    target_relative.replace('\\', "/")
                ),
            ));
        }

        match plan {
            CopyPlan::Recursive {
                source,
                skip_node_modules_and_git,
            } => {
                let filter = |entry: &Path| {
                    if !skip_node_modules_and_git {
                        return true;
                    }
                    let base = basename(entry);
                    base != "node_modules" && base != ".git"
                };
                copy_recursive(&source, &target, Some(&filter)).map_err(io_error)?;
            }
            CopyPlan::File { source } => {
                if let Some(parent) = target.parent() {
                    std::fs::create_dir_all(parent).map_err(io_error)?;
                }
                std::fs::copy(&source, &target).map_err(io_error)?;
            }
        }

        self.write_manual_marker(item_type.as_str(), &id, &target_relative, ctx)?;
        Ok(ManualImportResult {
            id,
            item_type: item_type.as_str(),
        })
    }

    fn write_manual_marker(
        &self,
        item_type: &str,
        id: &str,
        target: &str,
        ctx: &Context,
    ) -> Result<()> {
        let file = ctx
            .meow_root()
            .join(".marketplace")
            .join(format!("manual-{item_type}-{id}.json"));
        if let Some(parent) = file.parent() {
            std::fs::create_dir_all(parent).map_err(io_error)?;
        }
        let mut marker = Map::new();
        marker.insert("id".to_owned(), Value::String(id.to_owned()));
        marker.insert("type".to_owned(), Value::String(item_type.to_owned()));
        marker.insert("target".to_owned(), Value::String(target.to_owned()));
        marker.insert("addedAt".to_owned(), Value::String(now_iso()));
        write_json_atomic(&file, &Value::Object(marker)).map_err(io_error)
    }

    /// `manualMcpSave`：merge 进 `~/.meowcode/mcp.json` 并写 manual 标记。
    pub fn manual_mcp_save(
        &self,
        id: &str,
        server: Value,
        ctx: &Context,
    ) -> Result<ManualMcpSaveResult> {
        assert_safe_id_official(id)?;
        let has_url = server
            .get("url")
            .and_then(Value::as_str)
            .is_some_and(|url| !trim_js(url).is_empty());
        let has_command = server
            .get("command")
            .and_then(Value::as_str)
            .is_some_and(|command| !trim_js(command).is_empty());
        if !has_url && !has_command {
            return Err(Error::marketplace(
                ErrorCode::InvalidInput,
                "server config needs url or command",
            ));
        }
        let existing_manual = self.read_manual_marker("mcp", id, ctx)?;
        if existing_manual.is_none()
            && read_json_file(&marker_file("mcp", id, ctx))
                .map_err(Error::Other)?
                .is_some_and(|marker| js_truthy(&marker))
        {
            return Err(Error::marketplace(
                ErrorCode::Conflict,
                format!("mcp/{id} is already installed from the marketplace"),
            ));
        }
        let config = read_user_mcp(ctx)?;
        let mut servers = servers_of(&config);
        if existing_manual.is_none() && servers.get(id).is_some_and(js_truthy) {
            return Err(Error::marketplace(
                ErrorCode::Conflict,
                format!("mcp/{id} already exists in mcp.json (hand-edited)"),
            ));
        }
        let overwritten = servers.get(id).is_some_and(js_truthy);
        servers.insert(id.to_owned(), server);
        let mcp_file = ctx.meow_root().join("mcp.json");
        if let Some(parent) = mcp_file.parent() {
            std::fs::create_dir_all(parent).map_err(io_error)?;
        }
        write_json_atomic(&mcp_file, &with_servers(&config, servers)).map_err(io_error)?;
        self.write_manual_marker("mcp", id, "mcp.json", ctx)?;
        Ok(ManualMcpSaveResult {
            id: id.to_owned(),
            overwritten,
        })
    }

    /// `manualMcpToggle`：改 `mcp.json` 的 `enabled` 字段。
    pub fn manual_mcp_toggle(
        &self,
        id: &str,
        enabled: bool,
        ctx: &Context,
    ) -> Result<ManualMcpToggleResult> {
        if self.read_manual_marker("mcp", id, ctx)?.is_none() {
            return Err(Error::marketplace(
                ErrorCode::NotManaged,
                format!("mcp/{id} is not a manual entry"),
            ));
        }
        let config = read_user_mcp(ctx)?;
        let mut servers = servers_of(&config);
        if !servers.get(id).is_some_and(js_truthy) {
            return Err(Error::marketplace(
                ErrorCode::NotFound,
                format!("mcp/{id} not found in mcp.json"),
            ));
        }
        let mut updated = js_spread(servers.get(id));
        updated.insert("enabled".to_owned(), Value::Bool(enabled));
        servers.insert(id.to_owned(), Value::Object(updated));
        write_json_atomic(
            &ctx.meow_root().join("mcp.json"),
            &with_servers(&config, servers),
        )
        .map_err(io_error)?;
        Ok(ManualMcpToggleResult {
            id: id.to_owned(),
            enabled,
        })
    }

    /// `markerIds`：精确大小写地读安装 / 手动标记的 id 集合（Windows 文件名不区分大小写）。
    fn marker_ids(ctx: &Context) -> (Vec<String>, Vec<String>) {
        let Ok(entries) = std::fs::read_dir(ctx.meow_root().join(".marketplace")) else {
            return (Vec::new(), Vec::new());
        };
        let mut market = Vec::new();
        let mut manual = Vec::new();
        for entry in entries.filter_map(std::result::Result::ok) {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.ends_with(".json") {
                continue;
            }
            if let Some(rest) = name.strip_prefix("manual-mcp-") {
                manual.push(rest.trim_end_matches(".json").to_owned());
            } else if let Some(rest) = name.strip_prefix("mcp-") {
                market.push(rest.trim_end_matches(".json").to_owned());
            }
        }
        (market, manual)
    }

    /// `mcpRemoveLocal`：删掉 `mcp.json` 里没有任何标记的条目。
    pub fn mcp_remove_local(&self, id: &str, ctx: &Context) -> Result<()> {
        assert_safe_id_official(id)?;
        let (market, manual) = Self::marker_ids(ctx);
        if market.iter().any(|name| name == id) || manual.iter().any(|name| name == id) {
            return Err(Error::marketplace(
                ErrorCode::NotManaged,
                format!("mcp/{id} is managed by the marketplace"),
            ));
        }
        let config = read_user_mcp(ctx)?;
        let mut servers = servers_of(&config);
        if !servers.get(id).is_some_and(js_truthy) {
            return Err(Error::marketplace(
                ErrorCode::NotFound,
                format!("mcp/{id} not found in mcp.json"),
            ));
        }
        servers.remove(id);
        write_json_atomic(
            &ctx.meow_root().join("mcp.json"),
            &with_servers(&config, servers),
        )
        .map_err(io_error)?;
        Ok(())
    }
}

/// `path.join("skills", id)`：相对目标（冲突文案里会 `.replace(/\\/g, "/")`）。
fn join_relative(parts: &[&str]) -> String {
    parts.join(std::path::MAIN_SEPARATOR_STR)
}

/// `manualImport` 的复制计划：冲突检查全部通过之后才执行。
enum CopyPlan {
    /// `fs.cp(source, target, { recursive: true, filter? })`
    Recursive {
        source: PathBuf,
        skip_node_modules_and_git: bool,
    },
    /// `fs.mkdir(dirname(target))` + `fs.copyFile(source, target)`
    File { source: PathBuf },
}

// ---------------------------------------------------------------------------
// 社区来源
// ---------------------------------------------------------------------------

const COMMUNITY_MAX_FILE_BYTES: usize = 2 * 1024 * 1024;
const COMMUNITY_FETCH_TIMEOUT_MS: u64 = 15_000;
const COMMUNITY_MAX_CONCURRENT: usize = 12;
const COMMUNITY_CACHE_TTL_MS: i64 = 10 * 60 * 1000;
const COMMUNITY_RETRY_DELAY_MS: u64 = 1_500;

struct CommunityMemoryCache {
    items: Vec<CommunityItem>,
    at_ms: i64,
}

/// 社区安装器：按树下载写入官方同款安装目标，并写带 `version` 的安装标记。
///
/// 读路径的缓存 / 解析逻辑在 `community.rs` 里是私有的，安装要拿到条目目录下的全部 blob，
/// 所以这里按同一套规则再走一遍（内存 → 磁盘 → 网络 → 兜底）。
pub struct CommunityInstaller {
    client: Client,
    owner: String,
    repo: String,
    retries: u32,
    memory: Mutex<Option<CommunityMemoryCache>>,
}

impl CommunityInstaller {
    pub fn new(client: Client, options: CommunityOptions) -> Self {
        Self {
            client,
            owner: options.owner,
            repo: options.repo,
            retries: options.retries,
            memory: Mutex::new(None),
        }
    }

    /// 走 `meow-providers::net` 的真实传输（直连：Node 的社区源不套代理）。
    pub fn with_default_transport() -> Self {
        let proxy = meow_providers::net::resolve_proxy_url(
            &meow_providers::net::ProxyConfig::default(),
            &|_| None,
            None,
        );
        let transport = match meow_providers::net::ReqwestTransport::new(proxy.as_deref()) {
            Ok(transport) => Arc::new(transport) as Arc<dyn Transport>,
            Err(_) => Arc::new(UnusableTransport) as Arc<dyn Transport>,
        };
        Self::new(Client::new(transport), CommunityOptions::default())
    }

    fn tree_url(&self) -> String {
        format!(
            "https://api.gitcode.com/api/v5/repos/{}/{}/git/trees/main?recursive=1",
            self.owner, self.repo
        )
    }

    fn raw_url(&self, sha: &str, name: &str) -> String {
        format!(
            "https://raw.gitcode.com/{}/{}/blobs/{}/{}",
            self.owner,
            self.repo,
            sha,
            encode_uri_component(name)
        )
    }

    // ---- 下载 ---------------------------------------------------------------

    async fn fetch_text(&self, url: &str) -> Result<String> {
        let bytes = self.fetch_bytes(url).await?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    async fn fetch_bytes(&self, url: &str) -> Result<Vec<u8>> {
        let mut last_error: Option<String> = None;
        for attempt in 0..=self.retries {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_millis(
                    u64::from(attempt) * COMMUNITY_RETRY_DELAY_MS,
                ))
                .await;
            }
            match self.fetch_once(url).await {
                Ok(bytes) => return Ok(bytes),
                Err(FetchFailure::TooLarge) => {
                    return Err(Error::marketplace(
                        ErrorCode::InvalidId,
                        format!("community file too large: {url}"),
                    ));
                }
                Err(FetchFailure::Retryable(message)) => last_error = Some(message),
            }
        }
        Err(Error::Other(
            last_error.unwrap_or_else(|| "fetch failed".to_owned()),
        ))
    }

    async fn fetch_once(&self, url: &str) -> std::result::Result<Vec<u8>, FetchFailure> {
        let request = HttpRequest {
            method: "GET".to_owned(),
            url: url.to_owned(),
            headers: Vec::new(),
            body: Vec::new(),
        };
        let options = RetryOptions {
            attempts: 1,
            base_delay_ms: 0,
            max_delay_ms: 0,
            timeout_ms: COMMUNITY_FETCH_TIMEOUT_MS,
        };
        let response = self
            .client
            .fetch_with_retry(&request, &options, None)
            .await
            .map_err(|error| FetchFailure::Retryable(describe_net_error(&error)))?;
        if response.status == 403 || response.status == 429 {
            return Err(FetchFailure::Retryable(format!(
                "gitcode rate limited ({})",
                response.status
            )));
        }
        if !(200..300).contains(&response.status) {
            return Err(FetchFailure::Retryable(format!(
                "gitcode request failed ({}): {url}",
                response.status
            )));
        }
        let mut bytes: Vec<u8> = Vec::new();
        let mut body = response.body;
        while let Some(item) = body.next().await {
            match item {
                Ok(chunk) => bytes.extend_from_slice(&chunk),
                Err(error) => return Err(FetchFailure::Retryable(error.to_string())),
            }
        }
        if bytes.len() > COMMUNITY_MAX_FILE_BYTES {
            return Err(FetchFailure::TooLarge);
        }
        Ok(bytes)
    }

    // ---- 条目加载 -----------------------------------------------------------

    async fn load_items(&self, home_dir: &Path) -> Result<Vec<CommunityItem>> {
        if let Some(items) = self.fresh_memory_items() {
            return Ok(items);
        }
        if let Some(disk) = read_community_disk_cache(home_dir)
            && is_fresh_disk_cache(&disk)
        {
            self.set_memory(disk.items.clone());
            return Ok(disk.items);
        }
        match self.fetch_items().await {
            Ok(items) => {
                self.set_memory(items.clone());
                write_community_disk_cache(home_dir, &items);
                Ok(items)
            }
            Err(error) => {
                if let Some(items) = self.memory_items() {
                    return Ok(items);
                }
                if let Some(disk) = read_community_disk_cache(home_dir) {
                    self.set_memory(disk.items.clone());
                    return Ok(disk.items);
                }
                Err(error)
            }
        }
    }

    fn memory_items(&self) -> Option<Vec<CommunityItem>> {
        self.memory
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
            .map(|cache| cache.items.clone())
    }

    fn fresh_memory_items(&self) -> Option<Vec<CommunityItem>> {
        self.memory
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
            .filter(|cache| now_ms() - cache.at_ms < COMMUNITY_CACHE_TTL_MS)
            .map(|cache| cache.items.clone())
    }

    fn set_memory(&self, items: Vec<CommunityItem>) {
        *self
            .memory
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(CommunityMemoryCache {
            items,
            at_ms: now_ms(),
        });
    }

    async fn fetch_items(&self) -> Result<Vec<CommunityItem>> {
        let tree_text = self.fetch_text(&self.tree_url()).await?;
        let tree: Value =
            serde_json::from_str(&tree_text).map_err(|error| Error::Other(error.to_string()))?;
        let blobs: Vec<CachedBlob> = tree
            .get("tree")
            .and_then(Value::as_array)
            .map(|entries| {
                entries
                    .iter()
                    .filter_map(|entry| {
                        if entry.get("type").and_then(Value::as_str) != Some("blob") {
                            return None;
                        }
                        Some(CachedBlob {
                            path: entry.get("path")?.as_str()?.to_owned(),
                            sha: entry.get("sha")?.as_str()?.to_owned(),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();

        let blobs = Arc::new(blobs);
        let item_blobs: Vec<CachedBlob> = blobs
            .iter()
            .filter(|blob| blob.path.split('/').count() == 3 && blob.path.ends_with("/item.json"))
            .cloned()
            .collect();

        let fetched = futures_util::stream::iter(item_blobs.into_iter().map(|blob| {
            let blobs = Arc::clone(&blobs);
            async move {
                let text = self
                    .fetch_text(&self.raw_url(&blob.sha, "item.json"))
                    .await
                    .ok()?;
                let meta: Value = serde_json::from_str(&text).ok()?;
                parse_community_item(&meta, &blob.path, &blobs)
            }
        }))
        .buffered(COMMUNITY_MAX_CONCURRENT)
        .collect::<Vec<Option<CommunityItem>>>()
        .await;

        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        Ok(fetched
            .into_iter()
            .flatten()
            .filter(|entry| {
                seen.insert(format!(
                    "{}:{}",
                    js_string(entry.item.get("type")),
                    js_string(entry.item.get("id"))
                ))
            })
            .collect())
    }

    // ---- 安装 ---------------------------------------------------------------

    /// `install`：按树下载写入官方同款安装目标，并写带 `version` 的安装标记。
    pub async fn install(
        &self,
        id: &str,
        item_type: MarketItemType,
        ctx: &Context,
    ) -> Result<InstallResult> {
        assert_safe_id_community(id)?;
        let items = self.load_items(&ctx.home_dir).await?;
        let Some(entry) = items.into_iter().find(|candidate| {
            candidate.item.get("id").and_then(Value::as_str) == Some(id)
                && candidate.item.get("type").and_then(Value::as_str) == Some(item_type.as_str())
        }) else {
            return Err(Error::marketplace(
                ErrorCode::NotFound,
                format!("community item not found: {}/{id}", item_type.as_str()),
            ));
        };

        let overwritten = community_is_installed(&entry.item, ctx)?;
        let root = ctx.meow_root();

        match item_type {
            MarketItemType::Skill => {
                let target = root.join("skills").join(id);
                std::fs::create_dir_all(&target).map_err(io_error)?;
                let prefix = format!("skills/{id}/");
                let files: Vec<CachedBlob> = entry
                    .blobs
                    .iter()
                    .filter(|blob| blob.path != format!("skills/{id}/item.json"))
                    .cloned()
                    .collect();
                let downloads = futures_util::stream::iter(files.into_iter().map(|blob| {
                    let target = target.clone();
                    let prefix = prefix.clone();
                    async move {
                        assert_contained_path(&blob.path, "skills", id)?;
                        let relative = blob
                            .path
                            .strip_prefix(&prefix)
                            .unwrap_or(&blob.path)
                            .to_owned();
                        let dest = relative
                            .split('/')
                            .fold(target.clone(), |acc, part| acc.join(part));
                        let bytes = self
                            .fetch_bytes(&self.raw_url(&blob.sha, posix_basename(&blob.path)))
                            .await?;
                        if let Some(parent) = dest.parent() {
                            std::fs::create_dir_all(parent).map_err(io_error)?;
                        }
                        std::fs::write(&dest, &bytes).map_err(io_error)?;
                        Ok::<(), Error>(())
                    }
                }))
                .buffered(COMMUNITY_MAX_CONCURRENT)
                .collect::<Vec<Result<()>>>()
                .await;
                for result in downloads {
                    result?;
                }
            }
            MarketItemType::Plugin => {
                let wanted = format!("plugins/{id}/{id}.ts");
                let Some(blob) = entry.blobs.iter().find(|blob| blob.path == wanted) else {
                    return Err(Error::marketplace(
                        ErrorCode::NotFound,
                        format!("community plugin source missing: {id}"),
                    ));
                };
                let plugins_dir = root.join("plugins");
                let target = plugins_dir.join(format!("{id}.ts"));
                if let Some(parent) = target.parent() {
                    std::fs::create_dir_all(parent).map_err(io_error)?;
                }
                let bytes = self
                    .fetch_bytes(&self.raw_url(&blob.sha, &format!("{id}.ts")))
                    .await?;
                std::fs::write(&target, &bytes).map_err(io_error)?;
                // 图标 sidecar：加载器据此给描述符补 iconUrl（安装列表/输入框引用都靠它）。
                // 拉不到图标不影响安装本身。
                icon::clear_plugin_icon(&plugins_dir, id);
                if let Some(icon_name) = entry
                    .item
                    .get("icon")
                    .filter(|value| js_truthy(value))
                    .map(|value| js_string(Some(value)))
                {
                    let icon_path = format!("plugins/{id}/{icon_name}");
                    if let Some(icon_blob) = entry.blobs.iter().find(|blob| blob.path == icon_path)
                        && let Ok(icon_bytes) = self
                            .fetch_bytes(&self.raw_url(&icon_blob.sha, posix_basename(&icon_path)))
                            .await
                    {
                        icon::write_plugin_icon(&plugins_dir, id, &icon_name, &icon_bytes);
                    }
                }
            }
            MarketItemType::Mcp => {
                let meta = self.read_item_json(&entry).await;
                let server = match meta.as_ref().and_then(|meta| meta.get("server")) {
                    Some(value @ Value::Object(_)) => value.clone(),
                    _ => {
                        return Err(Error::marketplace(
                            ErrorCode::NotFound,
                            format!("community mcp entry malformed: {id}"),
                        ));
                    }
                };
                let config = read_user_mcp(ctx)?;
                let mut servers = servers_of(&config);
                servers.insert(id.to_owned(), server);
                let target = root.join("mcp.json");
                if let Some(parent) = target.parent() {
                    std::fs::create_dir_all(parent).map_err(io_error)?;
                }
                write_json_atomic(&target, &with_servers(&config, servers)).map_err(io_error)?;
            }
        }

        let marker = marker_file(item_type.as_str(), id, ctx);
        if let Some(parent) = marker.parent() {
            std::fs::create_dir_all(parent).map_err(io_error)?;
        }
        let mut payload = Map::new();
        payload.insert("id".to_owned(), Value::String(id.to_owned()));
        payload.insert(
            "type".to_owned(),
            Value::String(item_type.as_str().to_owned()),
        );
        payload.insert("source".to_owned(), Value::String("community".to_owned()));
        payload.insert("installedAt".to_owned(), Value::String(now_iso()));
        payload.insert(
            "version".to_owned(),
            entry
                .item
                .get("version")
                .cloned()
                .unwrap_or(Value::String("0.0.0".to_owned())),
        );
        write_json_atomic(&marker, &Value::Object(payload)).map_err(io_error)?;

        Ok(InstallResult {
            id: id.to_owned(),
            item_type: item_type.as_str(),
            overwritten,
        })
    }

    /// `readItemJson`：按 sha 重取 `item.json`，失败回 `None`。
    async fn read_item_json(&self, entry: &CommunityItem) -> Option<Value> {
        let blob = entry
            .blobs
            .iter()
            .find(|candidate| candidate.path.ends_with("/item.json"))?;
        let text = self
            .fetch_text(&self.raw_url(&blob.sha, "item.json"))
            .await
            .ok()?;
        serde_json::from_str(&text).ok()
    }
}

enum FetchFailure {
    Retryable(String),
    TooLarge,
}

fn describe_net_error(error: &NetError) -> String {
    match error {
        NetError::ResponseTimeout { .. } => "The operation was aborted due to timeout".to_owned(),
        other => other.to_string(),
    }
}

struct UnusableTransport;

impl Transport for UnusableTransport {
    fn send<'a>(
        &'a self,
        _request: HttpRequest,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = std::result::Result<meow_providers::net::HttpResponse, TransportError>,
                > + Send
                + 'a,
        >,
    > {
        Box::pin(async {
            Err(TransportError::Connect(
                "the HTTP transport could not be created".to_owned(),
            ))
        })
    }
}

fn community_is_installed(item: &Value, ctx: &Context) -> Result<bool> {
    let item_type = item.get("type").and_then(Value::as_str);
    if item_type == Some("mcp") {
        let config = read_user_mcp(ctx)?;
        let key = js_string(item.get("id"));
        return Ok(config
            .get("mcpServers")
            .and_then(|servers| servers.get(&key))
            .is_some_and(js_truthy));
    }
    let id = js_string(item.get("id"));
    if !is_safe_id(&id) {
        return Ok(false);
    }
    Ok(exists(&install_target(item_type, &id, ctx)))
}

/// `assertContainedPath`：路径必须落在 `<typeDir>/<id>/` 内且无穿越段。
fn assert_contained_path(target: &str, type_dir: &str, id: &str) -> Result<()> {
    let root = format!("{type_dir}/{id}");
    let normalized = posix_normalize(target);
    if normalized != root && !normalized.starts_with(&format!("{root}/")) {
        return Err(Error::marketplace(
            ErrorCode::InvalidId,
            format!("community path escapes item dir: {target}"),
        ));
    }
    Ok(())
}

/// `parseItem`：与 `community.rs` 同规则（`null` = 跳过这条）。
fn parse_community_item(
    meta: &Value,
    item_json_path: &str,
    blobs: &[CachedBlob],
) -> Option<CommunityItem> {
    let dir = posix_dirname(item_json_path);
    let segments: Vec<&str> = dir.split('/').collect();
    if segments.len() != 2 {
        return None;
    }
    let (dir_type, raw_id) = (segments[0], segments[1]);
    let item_type = MarketItemType::from_dir_name(dir_type)?;
    if let Some(declared) = meta.get("type").and_then(Value::as_str)
        && declared != item_type.as_str()
    {
        return None;
    }
    if !is_safe_id(raw_id) {
        return None;
    }
    let id = raw_id;

    let dir_prefix = format!("{dir}/");
    let dir_blobs: Vec<CachedBlob> = blobs
        .iter()
        .filter(|blob| blob.path.starts_with(&dir_prefix))
        .cloned()
        .collect();

    if item_type == MarketItemType::Skill
        && !dir_blobs
            .iter()
            .any(|blob| blob.path == format!("{dir}/SKILL.md"))
    {
        return None;
    }
    if item_type == MarketItemType::Plugin
        && !dir_blobs
            .iter()
            .any(|blob| blob.path == format!("{dir}/{id}.ts"))
    {
        return None;
    }
    if item_type == MarketItemType::Mcp && !meta.get("server").is_some_and(Value::is_object) {
        return None;
    }

    let name = match meta.get("name") {
        Some(Value::String(text)) if !trim_js(text).is_empty() => trim_js(text).to_owned(),
        _ => id.to_owned(),
    };
    let description = match meta.get("description") {
        Some(Value::String(text)) => {
            let collapsed = collapse_js_whitespace(text);
            utf16_prefix(trim_js(&collapsed), 240)
        }
        _ => String::new(),
    };
    let description = if description.is_empty() {
        format!("{id}（社区条目）")
    } else {
        description
    };
    let category = match meta.get("category") {
        Some(Value::String(text)) => text.clone(),
        _ => "效率提升".to_owned(),
    };
    let version = match meta.get("version") {
        Some(Value::String(text)) if !trim_js(text).is_empty() => trim_js(text).to_owned(),
        _ => "0.0.0".to_owned(),
    };
    let tags: Vec<Value> = match meta.get("tags") {
        Some(Value::Array(items)) => items
            .iter()
            .filter(|tag| tag.is_string())
            .take(4)
            .cloned()
            .collect(),
        _ => Vec::new(),
    };
    let icon = match meta.get("icon") {
        Some(Value::String(text)) if !trim_js(text).is_empty() => {
            Some(posix_basename(trim_js(text)).to_owned())
        }
        _ => None,
    };
    let requires_env: Option<Vec<Value>> = match meta.get("requiresEnv") {
        Some(Value::Array(items)) => Some(
            items
                .iter()
                .filter(|value| value.is_string())
                .cloned()
                .collect(),
        ),
        _ => None,
    };
    let author = trimmed_string(meta.get("author"));
    let homepage = trimmed_string(meta.get("homepage"));

    let mut map = Map::new();
    map.insert("id".to_owned(), Value::String(id.to_owned()));
    map.insert(
        "type".to_owned(),
        Value::String(item_type.as_str().to_owned()),
    );
    map.insert("name".to_owned(), Value::String(name));
    map.insert("description".to_owned(), Value::String(description));
    map.insert("category".to_owned(), Value::String(category));
    map.insert("source".to_owned(), Value::String("community".to_owned()));
    map.insert("tags".to_owned(), Value::Array(tags));
    map.insert("version".to_owned(), Value::String(version));
    map.insert(
        "entry".to_owned(),
        Value::String(if item_type == MarketItemType::Skill {
            dir.clone()
        } else {
            format!("{dir}/{id}.ts")
        }),
    );
    map.insert(
        "entryKind".to_owned(),
        Value::String(
            if item_type == MarketItemType::Skill {
                "dir"
            } else {
                "file"
            }
            .to_owned(),
        ),
    );
    if let Some(icon) = icon {
        map.insert("icon".to_owned(), Value::String(icon));
    }
    if item_type == MarketItemType::Mcp
        && let Some(requires_env) = requires_env
    {
        map.insert("requiresEnv".to_owned(), Value::Array(requires_env));
    }
    if let Some(author) = author {
        map.insert("author".to_owned(), Value::String(author));
    }
    if let Some(homepage) = homepage {
        map.insert("homepage".to_owned(), Value::String(homepage));
    }
    map.insert("channel".to_owned(), Value::String("community".to_owned()));

    Some(CommunityItem {
        item: Value::Object(map),
        blobs: dir_blobs,
    })
}

fn trimmed_string(value: Option<&Value>) -> Option<String> {
    match value {
        Some(Value::String(text)) if !trim_js(text).is_empty() => Some(trim_js(text).to_owned()),
        _ => None,
    }
}

// ---- 社区磁盘缓存（与 `community.rs` 同形状） --------------------------------

struct CommunityDiskCache {
    cached_at: String,
    items: Vec<CommunityItem>,
}

fn community_disk_cache_path(home_dir: &Path) -> PathBuf {
    home_dir
        .join(".meowcode")
        .join(".marketplace")
        .join("community-cache.json")
}

fn read_community_disk_cache(home_dir: &Path) -> Option<CommunityDiskCache> {
    let parsed = read_json_file(&community_disk_cache_path(home_dir))
        .ok()
        .flatten()?;
    let cached_at = parsed.get("cachedAt")?.as_str()?.to_owned();
    let raw_items = parsed.get("items")?.as_array()?;
    let items = raw_items
        .iter()
        .map(|entry| CommunityItem {
            item: entry.get("item").cloned().unwrap_or(Value::Null),
            blobs: entry
                .get("blobs")
                .and_then(Value::as_array)
                .map(|blobs| {
                    blobs
                        .iter()
                        .filter_map(|blob| {
                            Some(CachedBlob {
                                path: blob.get("path")?.as_str()?.to_owned(),
                                sha: blob.get("sha")?.as_str()?.to_owned(),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default(),
        })
        .collect();
    Some(CommunityDiskCache { cached_at, items })
}

/// `Date.now() - new Date(cachedAt).getTime() < CACHE_TTL_MS`；解析不了就是 NaN → 不新鲜。
fn is_fresh_disk_cache(disk: &CommunityDiskCache) -> bool {
    parse_iso_ms_simple(&disk.cached_at).is_some_and(|at| now_ms() - at < COMMUNITY_CACHE_TTL_MS)
}

fn write_community_disk_cache(home_dir: &Path, items: &[CommunityItem]) {
    let path = community_disk_cache_path(home_dir);
    let payload = Value::Object({
        let mut map = Map::new();
        map.insert("cachedAt".to_owned(), Value::String(now_iso()));
        map.insert(
            "items".to_owned(),
            Value::Array(
                items
                    .iter()
                    .map(|entry| {
                        let mut item = Map::new();
                        item.insert("item".to_owned(), entry.item.clone());
                        item.insert(
                            "blobs".to_owned(),
                            Value::Array(
                                entry
                                    .blobs
                                    .iter()
                                    .map(|blob| {
                                        let mut fields = Map::new();
                                        fields.insert(
                                            "path".to_owned(),
                                            Value::String(blob.path.clone()),
                                        );
                                        fields.insert(
                                            "sha".to_owned(),
                                            Value::String(blob.sha.clone()),
                                        );
                                        Value::Object(fields)
                                    })
                                    .collect(),
                            ),
                        );
                        Value::Object(item)
                    })
                    .collect(),
            ),
        );
        map
    });
    let _ = write_json_atomic(&path, &payload);
}

/// `new Date(text).getTime()`：`community.rs` 写盘的形状（`YYYY-MM-DDTHH:MM:SS.mmmZ`）够用。
fn parse_iso_ms_simple(text: &str) -> Option<i64> {
    let bytes = text.as_bytes();
    if bytes.len() != 24 || bytes[4] != b'-' || bytes[7] != b'-' || bytes[10] != b'T' {
        return None;
    }
    if bytes[13] != b':' || bytes[16] != b':' || bytes[19] != b'.' || bytes[23] != b'Z' {
        return None;
    }
    let year: i64 = text[0..4].parse().ok()?;
    let month: i64 = text[5..7].parse().ok()?;
    let day: i64 = text[8..10].parse().ok()?;
    let hour: i64 = text[11..13].parse().ok()?;
    let minute: i64 = text[14..16].parse().ok()?;
    let second: i64 = text[17..19].parse().ok()?;
    let milli: i64 = text[20..23].parse().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    if !(0..=23).contains(&hour) || !(0..=59).contains(&minute) || !(0..=60).contains(&second) {
        return None;
    }
    let days = days_from_civil(year, month, day);
    Some(days * 86_400_000 + hour * 3_600_000 + minute * 60_000 + second * 1_000 + milli)
}

/// Howard Hinnant 的 `days_from_civil`。
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let yoe = year.rem_euclid(400);
    let mp = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as i64)
}

// ---------------------------------------------------------------------------
// 第三方来源（ClawHub / SkillHub）
// ---------------------------------------------------------------------------

const TP_MAX_FILE_BYTES: usize = 2 * 1024 * 1024;
const TP_MAX_TOTAL_BYTES: usize = 20 * 1024 * 1024;
const TP_MAX_FILE_COUNT: usize = 200;
const TP_FETCH_TIMEOUT_MS: u64 = 15_000;
const TP_RETRY_DELAY_MS: u64 = 1_500;
const TP_TIMEOUT_MESSAGE: &str = "The operation was aborted due to timeout";

/// 第三方安装器：按文件清单逐个下载到临时目录（sha256 校验），整体 rename 进
/// `~/.meowcode/skills/<id>`，写官方同款安装标记。
pub struct ThirdPartyInstaller {
    transport: Arc<dyn Transport>,
    options: ThirdPartyOptions,
    owner_cache: Mutex<HashMap<String, String>>,
}

impl ThirdPartyInstaller {
    pub fn new(transport: Arc<dyn Transport>, options: ThirdPartyOptions) -> Self {
        Self {
            transport,
            options,
            owner_cache: Mutex::new(HashMap::new()),
        }
    }

    pub fn with_transport(transport: Arc<dyn Transport>) -> Self {
        Self::new(transport, ThirdPartyOptions::default())
    }

    async fn sleep_ms(&self, delay_ms: u64) {
        match &self.options.sleep {
            Some(sleep) => sleep(delay_ms).await,
            None => tokio::time::sleep(Duration::from_millis(delay_ms)).await,
        }
    }

    async fn send(
        &self,
        url: &str,
    ) -> std::result::Result<(meow_providers::net::HttpResponse, tokio::time::Instant), String>
    {
        let deadline = tokio::time::Instant::now() + Duration::from_millis(TP_FETCH_TIMEOUT_MS);
        let request = meow_providers::net::HttpRequest {
            method: "GET".to_owned(),
            url: url.to_owned(),
            headers: Vec::new(),
            body: Vec::new(),
        };
        match tokio::time::timeout_at(deadline, self.transport.send(request)).await {
            Ok(Ok(response)) => Ok((response, deadline)),
            Ok(Err(error)) => Err(error.to_string()),
            Err(_) => Err(TP_TIMEOUT_MESSAGE.to_owned()),
        }
    }

    async fn read_body(
        body: meow_providers::net::ByteStream,
        deadline: tokio::time::Instant,
    ) -> std::result::Result<Vec<u8>, String> {
        async fn drain(
            mut body: meow_providers::net::ByteStream,
        ) -> std::result::Result<Vec<u8>, String> {
            let mut bytes = Vec::new();
            while let Some(chunk) = body.next().await {
                bytes.extend_from_slice(&chunk.map_err(|error| error.to_string())?);
            }
            Ok(bytes)
        }
        match tokio::time::timeout_at(deadline, drain(body)).await {
            Ok(result) => result,
            Err(_) => Err(TP_TIMEOUT_MESSAGE.to_owned()),
        }
    }

    async fn attempt_text(
        &self,
        url: &str,
        pass_through: &[u16],
    ) -> std::result::Result<String, TpError> {
        let (response, deadline) = self.send(url).await.map_err(TpError::Other)?;
        let status = response.status;
        if pass_through.contains(&status) {
            let bytes = Self::read_body(response.body, deadline)
                .await
                .map_err(TpError::Other)?;
            return Ok(String::from_utf8_lossy(&bytes).into_owned());
        }
        if status == 429 || status >= 500 {
            return Err(TpError::Other(format!("upstream {status}: {url}")));
        }
        if !(200..300).contains(&status) {
            return Err(TpError::Other(format!(
                "upstream request failed ({status}): {url}"
            )));
        }
        let bytes = Self::read_body(response.body, deadline)
            .await
            .map_err(TpError::Other)?;
        let text = String::from_utf8_lossy(&bytes).into_owned();
        if meow_store::js::utf16_len(&text) > TP_MAX_FILE_BYTES {
            return Err(TpError::Marketplace {
                code: ErrorCode::InvalidId,
                message: format!("third-party file too large: {url}"),
            });
        }
        Ok(text)
    }

    async fn fetch_text(
        &self,
        url: &str,
        pass_through: &[u16],
    ) -> std::result::Result<String, TpError> {
        let mut last_error: Option<TpError> = None;
        for attempt in 0..=self.options.retries {
            if attempt > 0 {
                self.sleep_ms(u64::from(attempt) * TP_RETRY_DELAY_MS).await;
            }
            match self.attempt_text(url, pass_through).await {
                Ok(text) => return Ok(text),
                Err(error) => {
                    if matches!(error, TpError::Marketplace { .. }) {
                        return Err(error);
                    }
                    last_error = Some(error);
                }
            }
        }
        Err(last_error.unwrap_or_else(|| TpError::Other("fetch failed".to_owned())))
    }

    async fn fetch_json(&self, url: &str) -> std::result::Result<Value, TpError> {
        let text = self.fetch_text(url, &[]).await?;
        serde_json::from_str(&text).map_err(|error| TpError::Other(error.to_string()))
    }

    /// `clawhubFetchText`：409 `AMBIGUOUS_SKILL_SLUG` 时取第一个 owner 记住并带 `?owner=` 重试。
    async fn clawhub_fetch_text(
        &self,
        url: &mut TpUrl,
        slug: &str,
    ) -> std::result::Result<String, TpError> {
        let known_owner = self
            .owner_cache
            .lock()
            .ok()
            .and_then(|cache| cache.get(slug).cloned());
        if let Some(owner) = known_owner
            && !url.has("owner")
        {
            url.set("owner", &owner);
        }
        let text = self.fetch_text(&url.to_url(), &[409]).await?;
        let Ok(probe) = serde_json::from_str::<Value>(&text) else {
            // 非 JSON 响应（正常正文 / HTML）原样返回
            return Ok(text);
        };
        if probe.get("code").and_then(Value::as_str) != Some("AMBIGUOUS_SKILL_SLUG") {
            return Ok(text);
        }
        let resolved_owner = probe
            .get("matches")
            .and_then(|matches| matches.get(0))
            .and_then(|first| first.get("ownerHandle"))
            .filter(|value| js_truthy(value))
            .map(|value| js_string(Some(value)));
        let Some(resolved_owner) = resolved_owner else {
            return Err(TpError::Other(format!(
                "clawhub ambiguous slug without owner match: {slug}"
            )));
        };
        if let Ok(mut cache) = self.owner_cache.lock() {
            cache.insert(slug.to_owned(), resolved_owner.clone());
        }
        url.set("owner", &resolved_owner);
        self.fetch_text(&url.to_url(), &[]).await
    }

    async fn clawhub_detail_files(&self, slug: &str) -> std::result::Result<Vec<Value>, TpError> {
        let mut url = TpUrl::new(format!(
            "{}/api/v1/skills/{}",
            self.options.clawhub_base,
            encode_uri_component(slug)
        ));
        let text = self.clawhub_fetch_text(&mut url, slug).await?;
        let data: Value =
            serde_json::from_str(&text).map_err(|error| TpError::Other(error.to_string()))?;
        let skill = data.get("skill");
        if !skill
            .and_then(|skill| skill.get("slug"))
            .is_some_and(js_truthy)
        {
            return Err(TpError::Marketplace {
                code: ErrorCode::NotFound,
                message: format!("clawhub skill not found: {slug}"),
            });
        }
        let version = data
            .get("latestVersion")
            .and_then(|value| value.get("version"))
            .filter(|value| js_truthy(value))
            .or_else(|| {
                skill
                    .and_then(|skill| skill.get("latestVersion"))
                    .and_then(|value| value.get("version"))
                    .filter(|value| js_truthy(value))
            })
            .map(|value| js_string(Some(value)));
        let mut files: Vec<Value> = Vec::new();
        if let Some(version) = version {
            let mut version_url = TpUrl::new(format!(
                "{}/api/v1/skills/{}/versions/{}",
                self.options.clawhub_base,
                encode_uri_component(slug),
                encode_uri_component(&version)
            ));
            // 文件清单尽力而为；安装时会重取
            if let Ok(text) = self.clawhub_fetch_text(&mut version_url, slug).await
                && let Ok(version_data) = serde_json::from_str::<Value>(&text)
            {
                files = version_data
                    .get("version")
                    .and_then(|value| value.get("files"))
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
            }
        }
        Ok(files)
    }

    async fn skillhub_detail_files(&self, slug: &str) -> std::result::Result<Vec<Value>, TpError> {
        let data = self
            .fetch_json(&format!(
                "{}/api/v1/skills/{}",
                self.options.skillhub_base,
                encode_uri_component(slug)
            ))
            .await?;
        let skill = data.get("skill");
        if !skill
            .and_then(|skill| skill.get("slug"))
            .is_some_and(js_truthy)
        {
            return Err(TpError::Marketplace {
                code: ErrorCode::NotFound,
                message: format!("skillhub skill not found: {slug}"),
            });
        }
        let mut files: Vec<Value> = Vec::new();
        if let Ok(files_data) = self
            .fetch_json(&format!(
                "{}/api/v1/skills/{}/files",
                self.options.skillhub_base,
                encode_uri_component(slug)
            ))
            .await
        {
            files = files_data
                .get("files")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
        }
        Ok(files)
    }

    async fn clawhub_fetch_file(
        &self,
        slug: &str,
        file_path: &str,
    ) -> std::result::Result<String, TpError> {
        let mut url = TpUrl::new(format!(
            "{}/api/v1/skills/{}/file",
            self.options.clawhub_base,
            encode_uri_component(slug)
        ));
        url.set("path", file_path);
        self.clawhub_fetch_text(&mut url, slug).await
    }

    async fn skillhub_fetch_file(
        &self,
        slug: &str,
        file_path: &str,
    ) -> std::result::Result<String, TpError> {
        let mut url = TpUrl::new(format!(
            "{}/api/v1/skills/{}/file",
            self.options.skillhub_base,
            encode_uri_component(slug)
        ));
        url.set("path", file_path);
        self.fetch_text(&url.to_url(), &[]).await
    }

    /// `install`：逐个文件下载到临时目录（sha256 校验），整体 rename 进 skills/<id>。
    pub async fn install(&self, id: &str, ctx: &Context) -> Result<InstallResult> {
        let (source, slug) =
            assert_safe_thirdparty_id(id).map_err(|error| third_party_to_marketplace(&error))?;
        let files = match source {
            Source::Clawhub => self.clawhub_detail_files(&slug).await,
            Source::Skillhub => self.skillhub_detail_files(&slug).await,
        }
        .map_err(|error| tp_to_marketplace(&error))?;

        if files.is_empty() {
            return Err(Error::marketplace(
                ErrorCode::NotFound,
                format!("third-party skill has no file list: {id}"),
            ));
        }
        if !files
            .iter()
            .any(|file| file.get("path").and_then(Value::as_str) == Some("SKILL.md"))
        {
            return Err(Error::marketplace(
                ErrorCode::InvalidInput,
                format!("third-party skill has no SKILL.md: {id}"),
            ));
        }
        if files.len() > TP_MAX_FILE_COUNT {
            return Err(Error::marketplace(
                ErrorCode::InvalidInput,
                format!("third-party skill has too many files: {id}"),
            ));
        }
        let declared_total: usize = files.iter().map(file_size).sum();
        if files.iter().any(|file| file_size(file) > TP_MAX_FILE_BYTES)
            || declared_total > TP_MAX_TOTAL_BYTES
        {
            return Err(Error::marketplace(
                ErrorCode::InvalidInput,
                format!("third-party skill exceeds size limits: {id}"),
            ));
        }

        let root = ctx.meow_root();
        let target = root.join("skills").join(id);
        let overwritten = exists(&target);
        let tmp_dir = make_temp_dir("meowcode-thirdparty-")?;
        let outcome = self
            .install_files(
                id,
                &slug,
                source,
                &files,
                &target,
                overwritten,
                &tmp_dir,
                ctx,
            )
            .await;
        remove_path(&tmp_dir);
        outcome
    }

    #[allow(clippy::too_many_arguments)]
    async fn install_files(
        &self,
        id: &str,
        slug: &str,
        source: Source,
        files: &[Value],
        target: &Path,
        overwritten: bool,
        tmp_dir: &Path,
        ctx: &Context,
    ) -> Result<InstallResult> {
        let mut actual_total: usize = 0;
        for file in files {
            let file_path = js_string(file.get("path"));
            assert_safe_relative_file_path(&file_path)?;
            let content = match source {
                Source::Clawhub => self.clawhub_fetch_file(slug, &file_path).await,
                Source::Skillhub => self.skillhub_fetch_file(slug, &file_path).await,
            }
            .map_err(|error| tp_to_marketplace(&error))?;
            let size = content.len();
            if size > TP_MAX_FILE_BYTES {
                return Err(Error::marketplace(
                    ErrorCode::InvalidInput,
                    format!("third-party file too large: {file_path}"),
                ));
            }
            actual_total += size;
            if actual_total > TP_MAX_TOTAL_BYTES {
                return Err(Error::marketplace(
                    ErrorCode::InvalidInput,
                    format!("third-party skill exceeds size limits: {id}"),
                ));
            }
            if let Some(expected) = file.get("sha256").filter(|value| js_truthy(value)) {
                let expected = js_string(Some(expected)).to_lowercase();
                if sha256_hex(content.as_bytes()) != expected {
                    return Err(Error::marketplace(
                        ErrorCode::InvalidInput,
                        format!("checksum mismatch for {file_path}: {id}"),
                    ));
                }
            }
            let destination = file_path
                .split(['/', '\\'])
                .fold(tmp_dir.to_path_buf(), |acc, part| acc.join(part));
            if let Some(parent) = destination.parent() {
                std::fs::create_dir_all(parent).map_err(io_error)?;
            }
            std::fs::write(&destination, content.as_bytes()).map_err(io_error)?;
        }

        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).map_err(io_error)?;
        }
        if overwritten {
            remove_path(target);
        }
        if std::fs::rename(tmp_dir, target).is_err() {
            // 临时目录与目标跨盘：copy + 清理
            copy_recursive(tmp_dir, target, None).map_err(io_error)?;
            remove_path(tmp_dir);
        }

        let marker = marker_file("skill", id, ctx);
        if let Some(parent) = marker.parent() {
            std::fs::create_dir_all(parent).map_err(io_error)?;
        }
        let existing = read_json_file(&marker).ok().flatten();
        let marker_source = existing
            .as_ref()
            .and_then(|value| value.get("source"))
            .filter(|value| js_truthy(value))
            .cloned()
            .unwrap_or_else(|| Value::String(source.as_str().to_owned()));
        let mut payload = Map::new();
        payload.insert("id".to_owned(), Value::String(id.to_owned()));
        payload.insert("type".to_owned(), Value::String("skill".to_owned()));
        payload.insert("source".to_owned(), marker_source);
        payload.insert("installedAt".to_owned(), Value::String(now_iso()));
        write_json_atomic(&marker, &Value::Object(payload)).map_err(io_error)?;

        Ok(InstallResult {
            id: id.to_owned(),
            item_type: "skill",
            overwritten,
        })
    }
}

/// 第三方读路径的错误（安装阶段原样映射成 `MarketplaceError` / 普通 `Error`）。
enum TpError {
    Marketplace { code: ErrorCode, message: String },
    Other(String),
}

fn tp_to_marketplace(error: &TpError) -> Error {
    match error {
        TpError::Marketplace { code, message } => Error::marketplace(*code, message.clone()),
        TpError::Other(message) => Error::Other(message.clone()),
    }
}

fn third_party_to_marketplace(error: &ThirdPartyError) -> Error {
    match error {
        ThirdPartyError::Marketplace { code, message } => Error::marketplace(
            match code {
                MarketplaceErrorCode::NotFound => ErrorCode::NotFound,
                MarketplaceErrorCode::NotManaged => ErrorCode::NotManaged,
                MarketplaceErrorCode::InvalidId => ErrorCode::InvalidId,
                MarketplaceErrorCode::InvalidInput => ErrorCode::InvalidInput,
                MarketplaceErrorCode::Conflict => ErrorCode::Conflict,
            },
            message.clone(),
        ),
        ThirdPartyError::Other(message) => Error::Other(message.clone()),
    }
}

/// `file.size || 0`
fn file_size(file: &Value) -> usize {
    file.get("size")
        .and_then(Value::as_f64)
        .filter(|size| *size > 0.0 && !size.is_nan())
        .map_or(0, |size| size as usize)
}

/// `assertSafeRelativeFilePath`：安装内容里的相对路径必须无穿越段。
fn assert_safe_relative_file_path(file_path: &str) -> Result<()> {
    if file_path.is_empty()
        || file_path.chars().count() > 512
        || is_absolute_path(file_path)
        || file_path.contains('\0')
    {
        return Err(Error::marketplace(
            ErrorCode::InvalidId,
            format!("unsafe file path: {file_path}"),
        ));
    }
    let normalized = posix_normalize(file_path);
    if normalized.starts_with("..") || normalized.contains("../") || normalized == ".." {
        return Err(Error::marketplace(
            ErrorCode::InvalidId,
            format!("unsafe file path: {file_path}"),
        ));
    }
    Ok(())
}

/// `path.isAbsolute`：Windows 上 `C:\x` / `\x` / `\\server` 都算绝对。
fn is_absolute_path(text: &str) -> bool {
    let bytes = text.as_bytes();
    if bytes.len() >= 2 && bytes[1] == b':' && (bytes[0] as char).is_ascii_alphabetic() {
        return true;
    }
    text.starts_with('\\') || text.starts_with('/')
}

/// `fs.mkdtemp(path.join(os.tmpdir(), prefix))`
fn make_temp_dir(prefix: &str) -> Result<PathBuf> {
    let base = std::env::temp_dir();
    for _ in 0..64 {
        let candidate = base.join(format!(
            "{prefix}{}-{}",
            std::process::id(),
            TMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        match std::fs::create_dir(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(io_error(error)),
        }
    }
    Err(Error::Other(
        "could not create a temporary directory".to_owned(),
    ))
}

/// `URLSearchParams` 的等价物：保序、`form-urlencode` 序列化。
struct TpUrl {
    base: String,
    params: Vec<(String, String)>,
}

impl TpUrl {
    fn new(base: impl Into<String>) -> Self {
        Self {
            base: base.into(),
            params: Vec::new(),
        }
    }

    fn set(&mut self, key: &str, value: &str) {
        match self.params.iter_mut().find(|(name, _)| name == key) {
            Some(entry) => entry.1 = value.to_owned(),
            None => self.params.push((key.to_owned(), value.to_owned())),
        }
    }

    fn has(&self, key: &str) -> bool {
        self.params.iter().any(|(name, _)| name == key)
    }

    fn to_url(&self) -> String {
        if self.params.is_empty() {
            return self.base.clone();
        }
        let query = self
            .params
            .iter()
            .map(|(key, value)| format!("{}={}", form_urlencode(key), form_urlencode(value)))
            .collect::<Vec<_>>()
            .join("&");
        format!("{}?{}", self.base, query)
    }
}

/// `new URLSearchParams()` 的序列化：空格变 `+`，其余非 `A-Za-z0-9*-._` 百分号编码。
fn form_urlencode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'*' | b'-' | b'.' | b'_' => {
                out.push(*byte as char);
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// `createHash("sha256").update(content, "utf-8").digest("hex")`
pub fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut state: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let mut message = data.to_vec();
    let bit_len = (data.len() as u64) * 8;
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in message.chunks(64) {
        let mut w = [0u32; 64];
        for (index, word) in chunk.chunks(4).enumerate() {
            w[index] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for index in 16..64 {
            let s0 = w[index - 15].rotate_right(7)
                ^ w[index - 15].rotate_right(18)
                ^ (w[index - 15] >> 3);
            let s1 = w[index - 2].rotate_right(17)
                ^ w[index - 2].rotate_right(19)
                ^ (w[index - 2] >> 10);
            w[index] = w[index - 16]
                .wrapping_add(s0)
                .wrapping_add(w[index - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = state;
        for index in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[index])
                .wrapping_add(w[index]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        for (slot, value) in state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
            *slot = slot.wrapping_add(value);
        }
    }

    state
        .iter()
        .map(|word| format!("{word:08x}"))
        .collect::<String>()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_matches_the_node_digest() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        // 已知向量：Node `createHash("sha256").update("abc").digest("hex")`
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        // 多块（> 55 字节才需要第二个分组）
        assert_eq!(
            sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    #[test]
    fn relative_paths_reject_traversal_like_node() {
        assert!(assert_safe_relative_file_path("SKILL.md").is_ok());
        assert!(assert_safe_relative_file_path("assets/icon.svg").is_ok());
        assert!(assert_safe_relative_file_path("../escape.md").is_err());
        assert!(assert_safe_relative_file_path("a/../../b.md").is_err());
        assert!(assert_safe_relative_file_path("/etc/passwd").is_err());
        assert!(assert_safe_relative_file_path("C:\\Windows\\x").is_err());
        assert!(assert_safe_relative_file_path("").is_err());
    }

    #[test]
    fn spread_follows_javascript_object_spread() {
        let value: Value = serde_json::json!({ "a": 1, "b": 2 });
        let mut out = js_spread(Some(&value));
        out.insert("b".to_owned(), Value::from(3));
        assert_eq!(
            serde_json::to_string(&Value::Object(out)).unwrap(),
            r#"{"a":1,"b":3}"#
        );
        assert!(js_spread(Some(&Value::Null)).is_empty());
    }

    #[test]
    fn url_search_params_serialization() {
        let mut url = TpUrl::new("https://x/y");
        url.set("path", "a b");
        url.set("owner", "me");
        assert_eq!(url.to_url(), "https://x/y?path=a+b&owner=me");
        url.set("path", "c");
        assert_eq!(url.to_url(), "https://x/y?path=c&owner=me");
    }

    #[test]
    fn resolve_normalizes_dot_segments() {
        let cwd = Path::new("C:\\base");
        assert_eq!(
            resolve_from(cwd, "C:\\a\\b\\..\\c"),
            PathBuf::from("C:\\a\\c")
        );
        assert_eq!(
            resolve_from(cwd, "rel/x"),
            PathBuf::from("C:\\base\\rel\\x")
        );
    }
}
