//! 官方市场：bundles 目录的清单解析、列表、详情与官方 id 集合。
//!
//! 对应 `src/server/marketplace.ts` 的 `createMarketplaceStore`——**只搬读路径**
//! （`list` / `detail` / `ids`）。`install` / `uninstall` / `manualImport` / `mineList` /
//! `installedMcpList` 要动插件系统，留给 P3；`backfillSkillMarkers` / `writeManualMarkerFile`
//! 是写操作，同样不迁。
//!
//! 键序是契约：条目从 `index.json` 原样带出（`{ ...item, installed, envReady?, oauthCapable? }`），
//! 所以这里一律用 `serde_json::Value` 搬运，不重新定义结构体——`serde_json` 开了
//! `preserve_order`，键序与 `JSON.parse` 一致。
//!
//! 与 Node 的对齐点（都是踩过的坑）：
//! - `readJsonFile` 对 ENOENT 返回 `undefined`、对损坏文件**抛错**——两者在各处被不同地处理
//!   （`loadIndex` 整个 catch 掉，`readUserMcp` 不 catch）；
//! - `detail` 的 SKILL.md 正文按 **UTF-16 码元**截断（`body.length > 60_000`）；
//! - 图标按 `path.extname(...).toLowerCase()` 取 MIME，未知扩展名是 `application/octet-stream`；
//! - `installTarget` 对非法 id 抛 `invalid_id`，所以列表里一个坏 id 会让整条路由 400。

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use meow_store::js::{is_js_space, trim_js, utf16_len};
use serde::Serialize;
use serde_json::{Map, Value};

// ---------------------------------------------------------------------------
// 类型
// ---------------------------------------------------------------------------

/// `MarketItemType`。路由层按**原样字符串**校验（`type= skill ` 不算 `skill`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarketItemType {
    Skill,
    Plugin,
    Mcp,
}

impl MarketItemType {
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "skill" => Some(Self::Skill),
            "plugin" => Some(Self::Plugin),
            "mcp" => Some(Self::Mcp),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Skill => "skill",
            Self::Plugin => "plugin",
            Self::Mcp => "mcp",
        }
    }

    /// 社区收录仓库里的目录名（复数）。
    pub fn dir_name(self) -> &'static str {
        match self {
            Self::Skill => "skills",
            Self::Plugin => "plugins",
            Self::Mcp => "mcp",
        }
    }

    /// `DIR_TYPE_BY_FOLDER` 的反向查表。
    pub fn from_dir_name(name: &str) -> Option<Self> {
        match name {
            "skills" => Some(Self::Skill),
            "plugins" => Some(Self::Plugin),
            "mcp" => Some(Self::Mcp),
            _ => None,
        }
    }
}

/// `MarketplaceErrorCode`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorCode {
    NotFound,
    NotManaged,
    InvalidId,
    InvalidInput,
    Conflict,
}

impl ErrorCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotFound => "not_found",
            Self::NotManaged => "not_managed",
            Self::InvalidId => "invalid_id",
            Self::InvalidInput => "invalid_input",
            Self::Conflict => "conflict",
        }
    }

    /// `sendMarketplaceError` 的状态码映射：not_found→404、not_managed/conflict→409、其余 400。
    pub fn http_status(self) -> u16 {
        match self {
            Self::NotFound => 404,
            Self::NotManaged | Self::Conflict => 409,
            Self::InvalidId | Self::InvalidInput => 400,
        }
    }
}

/// `MarketplaceError`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarketplaceError {
    pub code: ErrorCode,
    pub message: String,
}

impl MarketplaceError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

/// 读路径的失败原因。`Other` 对应 Node 里非 `MarketplaceError` 的异常：路由层按
/// `sendMarketplaceError`（500 `marketplace_failed`）或最外层 catch-all（400 `invalid_request`）
/// 处理，取决于具体分支有没有自己的 try/catch。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    Marketplace(MarketplaceError),
    Other(String),
}

impl Error {
    pub fn message(&self) -> &str {
        match self {
            Self::Marketplace(error) => &error.message,
            Self::Other(message) => message,
        }
    }

    pub fn is_not_found(&self) -> bool {
        matches!(self, Self::Marketplace(error) if error.code == ErrorCode::NotFound)
    }

    pub fn marketplace(code: ErrorCode, message: impl Into<String>) -> Self {
        Self::Marketplace(MarketplaceError::new(code, message))
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.message())
    }
}

pub type Result<T> = std::result::Result<T, Error>;

/// `MarketplaceContext` / `CommunityContext`：两个源共用同一个 `homeDir`。
#[derive(Debug, Clone)]
pub struct Context {
    pub home_dir: PathBuf,
}

impl Context {
    pub fn new(home_dir: impl Into<PathBuf>) -> Self {
        Self {
            home_dir: home_dir.into(),
        }
    }

    /// `path.join(homeDir, ".meowcode")`
    pub fn meow_root(&self) -> PathBuf {
        self.home_dir.join(".meowcode")
    }
}

/// `list()` 的结果：条目数组 + 图标 data URL 表（key = `"<type>:<id>"`）。
#[derive(Debug, Clone, PartialEq)]
pub struct ListResult {
    pub entries: Vec<Value>,
    pub icons: Map<String, Value>,
}

/// `detail()` 的结果。键序是契约：`{ item, detail? }`。
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Detail {
    pub item: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

// ---------------------------------------------------------------------------
// 与 Node 对齐的小工具（社区源也复用）
// ---------------------------------------------------------------------------

/// `ID_PATTERN` + `!id.includes("..")`。
pub fn is_safe_id(id: &str) -> bool {
    let mut chars = id.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !first.is_ascii_alphanumeric() {
        return false;
    }
    if !chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')) {
        return false;
    }
    !id.contains("..")
}

/// `String(value)`：模板串里 `${item.id}` 对 `undefined` / `null` 的写法。
pub fn js_string(value: Option<&Value>) -> String {
    match value {
        None => "undefined".to_owned(),
        Some(Value::Null) => "null".to_owned(),
        Some(Value::String(text)) => text.clone(),
        Some(Value::Bool(flag)) => flag.to_string(),
        Some(Value::Number(number)) => match number.as_i64() {
            Some(int) => int.to_string(),
            None => number.to_string(),
        },
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| js_string(Some(item)))
            .collect::<Vec<_>>()
            .join(","),
        Some(Value::Object(_)) => "[object Object]".to_owned(),
    }
}

/// `Boolean(value)`。
pub fn js_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().is_some_and(|n| n != 0.0 && !n.is_nan()),
        Value::String(text) => !text.is_empty(),
        _ => true,
    }
}

/// `value?.` 的真值判断：缺省 / `null` / 空串都当没有。
pub fn truthy_str(value: Option<&Value>) -> Option<&str> {
    value
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
}

/// `text.indexOf(needle, from)`；`from` 落在字符中间时按找不到处理（Node 不会那样切）。
pub fn find_from(text: &str, needle: &str, from: usize) -> Option<usize> {
    if from > text.len() || !text.is_char_boundary(from) {
        return None;
    }
    text[from..].find(needle).map(|index| index + from)
}

/// `text.replace(/^\n+/, "")`
pub fn strip_leading_newlines(text: &str) -> &str {
    text.trim_start_matches('\n')
}

/// 取前 `units` 个 UTF-16 码元（整字符，不拆代理对）。
///
/// 与 JS 的 `text.slice(0, units)` 只在「截断点正好落在代理对中间」时不同：Node 会留下一个
/// 孤立的高代理，`JSON.stringify` 把它写成 `\udXXX`；Rust 的字符串存不下孤立代理，这里整字符
/// 少取一个码元。60k 截断的正文恰好在 emoji 中间断开才会踩到。
pub fn utf16_prefix(text: &str, units: usize) -> String {
    let mut used = 0usize;
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        let next = used + c.len_utf16();
        if next > units {
            break;
        }
        out.push(c);
        used = next;
    }
    out
}

/// `path.extname`：只看最后一段，`.svg` 这种点开头的文件名没有扩展名。
pub fn extname(path: &str) -> &str {
    let base = path.rsplit(['/', '\\']).next().unwrap_or(path);
    match base.rfind('.') {
        Some(0) | None => "",
        Some(index) => &base[index..],
    }
}

/// `.replace(/\s+/g, " ")`：JS 的 `\s`（含 U+FEFF，不含 U+0085）。
pub fn collapse_js_whitespace(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_run = false;
    for c in text.chars() {
        if is_js_space(c) {
            if !in_run {
                out.push(' ');
                in_run = true;
            }
        } else {
            out.push(c);
            in_run = false;
        }
    }
    out
}

/// 与官方市场同构的 SKILL.md 正文提取：去 frontmatter、trim、60k 截断。
///
/// ```text
/// normalized = raw.replace(/\r\n/g, "\n")
/// end = normalized.startsWith("---\n") ? normalized.indexOf("\n---", 4) : -1
/// body = end >= 0 ? normalized.slice(end + 4).replace(/^\n+/, "").trim() : normalized.trim()
/// return body.length > 60_000 ? `${body.slice(0, 59_999)}…` : body
/// ```
pub fn skill_body(raw: &str) -> String {
    let normalized = raw.replace("\r\n", "\n");
    let end = if normalized.starts_with("---\n") {
        find_from(&normalized, "\n---", 4)
    } else {
        None
    };
    let body = match end {
        Some(end) => trim_js(strip_leading_newlines(&normalized[end + 4..])),
        None => trim_js(&normalized),
    };
    if utf16_len(body) > 60_000 {
        format!("{}…", utf16_prefix(body, 59_999))
    } else {
        body.to_owned()
    }
}

/// `readJsonFile`：ENOENT → `Ok(None)`；其余读失败与解析失败 → `Err`（Node 抛错）。
pub fn read_json_file(path: &Path) -> std::result::Result<Option<Value>, String> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|error| error.to_string()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.to_string()),
    }
}

/// `path.join(bundlesDir, ...)`
pub fn join_bundle(dir: &Path, entry: &str) -> PathBuf {
    dir.join(entry)
}

/// `encodeURIComponent`
pub fn encode_uri_component(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.as_bytes() {
        match byte {
            b'A'..=b'Z'
            | b'a'..=b'z'
            | b'0'..=b'9'
            | b'-'
            | b'_'
            | b'.'
            | b'!'
            | b'~'
            | b'*'
            | b'\''
            | b'('
            | b')' => out.push(*byte as char),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// `path.posix.dirname`（Node 的实现：末尾连续斜杠一起跳过）。
pub fn posix_dirname(path: &str) -> String {
    if path.is_empty() {
        return ".".to_owned();
    }
    let bytes = path.as_bytes();
    let has_root = bytes[0] == b'/';
    let mut end: Option<usize> = None;
    let mut matched_slash = true;
    let mut index = bytes.len();
    while index > 1 {
        index -= 1;
        if bytes[index] == b'/' {
            if !matched_slash {
                end = Some(index);
                break;
            }
        } else {
            matched_slash = false;
        }
    }
    match end {
        None => if has_root { "/" } else { "." }.to_owned(),
        Some(end) if has_root && end == 1 => "//".to_owned(),
        Some(end) => path[..end].to_owned(),
    }
}

/// `path.posix.basename`（`/` 与 `//` 的 basename 是空串）。
pub fn posix_basename(path: &str) -> &str {
    if path.is_empty() {
        return "";
    }
    let bytes = path.as_bytes();
    let mut end = bytes.len();
    while end > 0 && bytes[end - 1] == b'/' {
        end -= 1;
    }
    if end == 0 {
        return "";
    }
    let start = path[..end].rfind('/').map_or(0, |index| index + 1);
    &path[start..end]
}

/// `path.posix.normalize`：够 `assertContainedPath` 用。
pub fn posix_normalize(path: &str) -> String {
    if path.is_empty() {
        return ".".to_owned();
    }
    let is_absolute = path.starts_with('/');
    let trailing = path.len() > 1 && path.ends_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for segment in path.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                if parts.last().is_some_and(|last| *last != "..") {
                    parts.pop();
                } else if !is_absolute {
                    parts.push("..");
                }
            }
            other => parts.push(other),
        }
    }
    let mut out = String::new();
    if is_absolute {
        out.push('/');
    }
    out.push_str(&parts.join("/"));
    if out.is_empty() {
        return ".".to_owned();
    }
    if trailing && !out.ends_with('/') {
        out.push('/');
    }
    out
}

/// `parseMarkdownFrontmatter`（`src/plugins/frontmatter.ts`）。
///
/// 逐行 `^([A-Za-z_][A-Za-z0-9_-]*)\s*:\s*(.*)$` 匹配 `line.trim()`；值里带行终止符（`\r` /
/// U+2028 / U+2029）时整行匹配不上——`.` 不跨行终止符，`$` 又只认串尾。
pub fn parse_markdown_frontmatter(raw: &str) -> (HashMap<String, String>, String) {
    let normalized = raw.replace("\r\n", "\n");
    let mut meta: HashMap<String, String> = HashMap::new();
    if !normalized.starts_with("---\n") {
        return (meta, trim_js(&normalized).to_owned());
    }
    let Some(end) = find_from(&normalized, "\n---", 4) else {
        return (meta, trim_js(&normalized).to_owned());
    };
    let body = trim_js(strip_leading_newlines(&normalized[end + 4..])).to_owned();
    for line in normalized[4..end].split('\n') {
        let line = trim_js(line);
        let Some((key, value)) = frontmatter_line(line) else {
            continue;
        };
        meta.insert(key.to_ascii_lowercase(), value);
    }
    (meta, body)
}

fn is_line_terminator(c: char) -> bool {
    matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}')
}

/// 一行 frontmatter → `(键, 值)`；匹配不上返回 `None`。
fn frontmatter_line(line: &str) -> Option<(&str, String)> {
    let bytes = line.as_bytes();
    let first = *bytes.first()?;
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return None;
    }
    let mut index = 1;
    while index < bytes.len()
        && (bytes[index].is_ascii_alphanumeric() || matches!(bytes[index], b'_' | b'-'))
    {
        index += 1;
    }
    let key = &line[..index];
    // `\s*`（贪婪）
    while index < line.len() && line[index..].chars().next().is_some_and(is_js_space) {
        index += line[index..].chars().next()?.len_utf8();
    }
    if bytes.get(index) != Some(&b':') {
        return None;
    }
    index += 1;
    while index < line.len() && line[index..].chars().next().is_some_and(is_js_space) {
        index += line[index..].chars().next()?.len_utf8();
    }
    let value = &line[index..];
    if value.chars().any(is_line_terminator) {
        return None;
    }
    // `match[2].trim().replace(/^["']|["']$/g, "")`
    let trimmed = trim_js(value);
    let unquoted = trimmed
        .strip_prefix(['"', '\''])
        .unwrap_or(trimmed)
        .to_owned();
    let unquoted = unquoted
        .strip_suffix(['"', '\''])
        .unwrap_or(&unquoted)
        .to_owned();
    Some((key, unquoted))
}

// ---------------------------------------------------------------------------
// Store
// ---------------------------------------------------------------------------

/// 官方市场存储：bundles 只读。纯 fs 逻辑，路由层放在 `spawn_blocking` 里跑。
#[derive(Debug, Clone)]
pub struct MarketplaceStore {
    /// `MEOWCODE_MARKETPLACE_DIR`；空串与缺省一样按「没有 bundles」处理（Node 的 `!bundlesDir`）。
    bundles_dir: Option<PathBuf>,
}

impl MarketplaceStore {
    pub fn new(bundles_dir: Option<PathBuf>) -> Self {
        Self { bundles_dir }
    }

    /// 全部官方条目的 `"<type>:<id>"` 键集（社区源用来跳过与官方撞名的条目）。
    pub fn ids(&self) -> BTreeSet<String> {
        self.load_index()
            .iter()
            .map(|item| {
                format!(
                    "{}:{}",
                    js_string(item.get("type")),
                    js_string(item.get("id"))
                )
            })
            .collect()
    }

    /// 索引 + 每项 installed/envReady/oauthCapable 状态 + 图标 dataUrl 表（key = `"<type>:<id>"`）。
    pub fn list(&self, ctx: &Context) -> Result<ListResult> {
        let index_items = self.load_index();
        let mut entries = Vec::with_capacity(index_items.len());
        for item in &index_items {
            let installed = self.is_installed(item, ctx)?;
            let env_ready = env_ready_for(item)?;
            let oauth_capable = if item.get("type").and_then(Value::as_str) == Some("mcp")
                && installed
                && self.bundles_dir.is_some()
            {
                Some(self.is_remote_mcp_bundle(item))
            } else {
                None
            };
            let mut entry = item.clone();
            let Value::Object(map) = &mut entry else {
                // 索引里塞了非对象：Node 的 `{ ...item }` 会把字符串摊成下标键，这里不追这个语义
                entries.push(entry);
                continue;
            };
            map.insert("installed".to_owned(), Value::Bool(installed));
            if let Some(ready) = env_ready {
                map.insert("envReady".to_owned(), Value::Bool(ready));
            }
            if let Some(capable) = oauth_capable {
                map.insert("oauthCapable".to_owned(), Value::Bool(capable));
            }
            entries.push(entry);
        }

        let mut icons = Map::new();
        for item in &index_items {
            if !item.get("icon").is_some_and(js_truthy) {
                continue;
            }
            let key = format!(
                "{}:{}",
                js_string(item.get("type")),
                js_string(item.get("id"))
            );
            if let Some(url) = self.icon_data_url(item)? {
                icons.insert(key, Value::String(url));
            }
        }
        Ok(ListResult { entries, icons })
    }

    /// 详情：skill → SKILL.md 正文；plugin → usage；mcp → 仅条目。
    pub fn detail(&self, id: &str, item_type: MarketItemType, _ctx: &Context) -> Result<Detail> {
        assert_safe_id_official(id)?;
        let items = self.load_index();
        let item = items.iter().find(|entry| {
            entry.get("id").and_then(Value::as_str) == Some(id)
                && entry.get("type").and_then(Value::as_str) == Some(item_type.as_str())
        });
        let Some(item) = item else {
            return Err(Error::marketplace(
                ErrorCode::NotFound,
                format!("marketplace item not found: {}/{id}", item_type.as_str()),
            ));
        };
        if item_type == MarketItemType::Skill {
            let Some(dir) = &self.bundles_dir else {
                return Ok(Detail {
                    item: item.clone(),
                    detail: None,
                });
            };
            let path = join_bundle(dir, &js_string(item.get("entry"))).join("SKILL.md");
            // 读不到（缺文件 / 是目录 / 无权限）都退化成「只有条目」，不报错
            return Ok(match std::fs::read(&path) {
                Ok(bytes) => Detail {
                    item: item.clone(),
                    detail: Some(skill_body(&String::from_utf8_lossy(&bytes))),
                },
                Err(_) => Detail {
                    item: item.clone(),
                    detail: None,
                },
            });
        }
        let detail = match item.get("usage") {
            Some(usage) if js_truthy(usage) => Some(js_string(Some(usage))),
            _ => None,
        };
        Ok(Detail {
            item: item.clone(),
            detail,
        })
    }

    // ---- 内部 ----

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
    ///
    /// `installTarget` 的 `assertSafeId` 抛出的 `invalid_id` 被 Node 的 `try { fs.stat } catch`
    /// 一起吞掉 → 非法 id 只是「没装」，不会让整条路由 400。真正会 400 的是 `iconDataUrl`
    /// 里那个不在 try/catch 里的 `assertSafeId`。
    fn is_installed(&self, item: &Value, ctx: &Context) -> Result<bool> {
        let item_type = item.get("type").and_then(Value::as_str);
        if item_type == Some("mcp") {
            let config = read_user_mcp(ctx)?;
            let key = js_string(item.get("id"));
            let present = config
                .get("mcpServers")
                .and_then(|servers| servers.get(&key))
                .is_some_and(js_truthy);
            return Ok(present);
        }
        let id = js_string(item.get("id"));
        if !is_safe_id(&id) {
            return Ok(false);
        }
        Ok(std::fs::metadata(install_target(item_type, &id, ctx)).is_ok())
    }

    /// `isRemoteMcpBundle`：bundle 里 `server.url` 是非空串才算远程（读不到 / 损坏都算 false）。
    fn is_remote_mcp_bundle(&self, item: &Value) -> bool {
        let Some(dir) = &self.bundles_dir else {
            return false;
        };
        let path = join_bundle(dir, &js_string(item.get("entry")));
        let bundle = read_json_file(&path).ok().flatten();
        bundle
            .as_ref()
            .and_then(|value| value.get("server"))
            .and_then(|server| server.get("url"))
            .and_then(Value::as_str)
            .is_some_and(|url| !url.is_empty())
    }

    /// 图标 → data URL。`assertSafeId(item.id)` 会抛错，所以索引里的坏 id 会让整条路由 400。
    fn icon_data_url(&self, item: &Value) -> Result<Option<String>> {
        let Some(dir) = &self.bundles_dir else {
            return Ok(None);
        };
        if !item.get("icon").is_some_and(js_truthy) {
            return Ok(None);
        }
        let icon = js_string(item.get("icon"));
        assert_safe_id_official(&js_string(item.get("id")))?;
        if icon.contains("..") {
            return Ok(None);
        }
        let Ok(bytes) = std::fs::read(join_bundle(dir, &icon)) else {
            return Ok(None);
        };
        Ok(Some(format!(
            "data:{};base64,{}",
            official_icon_mime(&extname(&icon).to_lowercase()),
            STANDARD.encode(&bytes)
        )))
    }
}

/// `assertSafeId`（官方）：`invalid marketplace id: ${id}`。
pub fn assert_safe_id_official(id: &str) -> Result<()> {
    if is_safe_id(id) {
        Ok(())
    } else {
        Err(Error::marketplace(
            ErrorCode::InvalidId,
            format!("invalid marketplace id: {id}"),
        ))
    }
}

/// `assertSafeId`（社区）：`invalid community id: ${id}`。
pub fn assert_safe_id_community(id: &str) -> Result<()> {
    if is_safe_id(id) {
        Ok(())
    } else {
        Err(Error::marketplace(
            ErrorCode::InvalidId,
            format!("invalid community id: {id}"),
        ))
    }
}

/// `installTarget`：type+id → 安装目标路径（两个源同形）。
pub fn install_target(item_type: Option<&str>, id: &str, ctx: &Context) -> PathBuf {
    let root = ctx.meow_root();
    match item_type {
        Some("skill") => root.join("skills").join(id),
        Some("plugin") => root.join("plugins").join(format!("{id}.ts")),
        _ => root.join("mcp.json"),
    }
}

/// `markerFile`：`~/.meowcode/.marketplace/<type>-<id>.json`（两个源同形）。
pub fn marker_file(item_type: &str, id: &str, ctx: &Context) -> PathBuf {
    ctx.meow_root()
        .join(".marketplace")
        .join(format!("{item_type}-{id}.json"))
}

/// `readUserMcp`：官方与社区共用的读法。
pub fn read_user_mcp(ctx: &Context) -> Result<Value> {
    let config = read_json_file(&ctx.meow_root().join("mcp.json")).map_err(Error::Other)?;
    Ok(match config {
        // `config && typeof config === "object"`：数组也算 object，null / 标量都回退 {}
        Some(value) if value.is_object() || value.is_array() => value,
        _ => Value::Object(Map::new()),
    })
}

/// `envReady`：`type === "mcp" && requiresEnv` 时逐个看进程环境变量在不在且非空。
///
/// `requiresEnv` 是空数组时也算真值——`[].every(...)` 是 `true`，`envReady` 键照样出现。
pub fn env_ready_for(item: &Value) -> Result<Option<bool>> {
    if item.get("type").and_then(Value::as_str) != Some("mcp") {
        return Ok(None);
    }
    let requires = item.get("requiresEnv");
    if !requires.is_some_and(js_truthy) {
        return Ok(None);
    }
    let Some(Value::Array(names)) = requires else {
        // Node：`requiresEnv.every is not a function` → 整条路由抛错
        return Err(Error::Other(
            "item.requiresEnv.every is not a function".to_owned(),
        ));
    };
    Ok(Some(names.iter().all(|name| {
        std::env::var(js_string(Some(name))).is_ok_and(|value| !value.is_empty())
    })))
}

/// 官方 bundles 的图标 MIME 表（只有 svg / png / ico，其余是 octet-stream）。
fn official_icon_mime(ext: &str) -> &'static str {
    match ext {
        ".svg" => "image/svg+xml",
        ".png" => "image/png",
        ".ico" => "image/x-icon",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_ids_follow_the_pattern_and_reject_traversal() {
        assert!(is_safe_id("demo-skill"));
        assert!(is_safe_id("a.b_c-1"));
        assert!(is_safe_id("A1"));
        assert!(!is_safe_id(""));
        assert!(!is_safe_id("-leading"));
        assert!(!is_safe_id("_leading"));
        assert!(!is_safe_id(".leading"));
        assert!(!is_safe_id("Bad ID"));
        assert!(!is_safe_id("a..b"));
        assert!(!is_safe_id("a\n"));
    }

    #[test]
    fn skill_body_strips_frontmatter_and_trims() {
        assert_eq!(
            skill_body("---\nname: x\ndescription: d\n---\n\n正文\n\n"),
            "正文"
        );
        assert_eq!(skill_body("---\r\nname: x\r\n---\r\n正文\r\n"), "正文");
        assert_eq!(skill_body("  没有 frontmatter  "), "没有 frontmatter");
        // 未闭合的 frontmatter：整段当正文
        assert_eq!(skill_body("---\nname: x\nbody"), "---\nname: x\nbody");
        // `---\n---` 里的 `\n---` 在下标 3，`indexOf(…, 4)` 找不到
        assert_eq!(skill_body("---\n---\nbody"), "---\n---\nbody");
    }

    #[test]
    fn skill_body_truncates_at_sixty_thousand_utf16_units() {
        let body = "x".repeat(60_001);
        let detail = skill_body(&body);
        assert_eq!(detail.chars().count(), 60_000);
        assert!(detail.ends_with('…'));
        assert_eq!(skill_body(&"x".repeat(60_000)), "x".repeat(60_000));
    }

    #[test]
    fn frontmatter_matches_the_node_regex() {
        let (meta, body) = parse_markdown_frontmatter(
            "---\nName: upper\nDESCRIPTION: \"  spaced  \"\nna me-x: 不匹配\n1digit: x\n spaced: 值\nother: a\rb\n---\n正文",
        );
        assert_eq!(meta.get("name").map(String::as_str), Some("upper"));
        // 键小写化；值 trim 后只剥一层前引号与一层后引号
        assert_eq!(
            meta.get("description").map(String::as_str),
            Some("  spaced  ")
        );
        // 值里带孤立 \r：`.` 不跨行终止符，`$` 又只认串尾 → 整行匹配不上
        assert_eq!(meta.get("other"), None);
        assert_eq!(meta.get("spaced").map(String::as_str), Some("值"));
        assert_eq!(meta.get("na me-x"), None);
        assert_eq!(meta.get("1digit"), None);
        assert_eq!(body, "正文");
    }

    #[test]
    fn frontmatter_strips_one_leading_and_one_trailing_quote() {
        let (meta, _) =
            parse_markdown_frontmatter("---\na: \"x\"\nb: 'y'\nc: \"p\"q\"\nd: \"\ne: \"\n---\n");
        assert_eq!(meta["a"], "x");
        assert_eq!(meta["b"], "y");
        assert_eq!(meta["c"], "p\"q");
        assert_eq!(meta["d"], "");
        assert_eq!(meta["e"], "");
    }

    #[test]
    fn frontmatter_without_a_fence_is_all_body() {
        let (meta, body) = parse_markdown_frontmatter("  只有正文  ");
        assert!(meta.is_empty());
        assert_eq!(body, "只有正文");
    }

    #[test]
    fn extname_matches_path_extname() {
        assert_eq!(extname("icons/a.svg"), ".svg");
        assert_eq!(extname("icons/a.SVG"), ".SVG");
        assert_eq!(extname("icons/a"), "");
        assert_eq!(extname("icons/.svg"), "");
        assert_eq!(extname("icons/a."), ".");
        assert_eq!(extname("icons/a.b.svg"), ".svg");
    }

    #[test]
    fn posix_helpers_match_node_path_posix() {
        assert_eq!(posix_dirname("skills/demo/item.json"), "skills/demo");
        assert_eq!(posix_dirname("item.json"), ".");
        assert_eq!(posix_dirname("/item.json"), "/");
        assert_eq!(posix_dirname("skills//item.json"), "skills/");
        assert_eq!(posix_basename("a/b/c.svg"), "c.svg");
        assert_eq!(posix_basename("a/b/"), "b");
        assert_eq!(posix_basename("/"), "");
        assert_eq!(posix_basename(".."), "..");
        assert_eq!(posix_normalize("skills/x/.."), "skills");
        assert_eq!(posix_normalize("skills/x/./y"), "skills/x/y");
        assert_eq!(posix_normalize("a/b/../"), "a/");
    }

    #[test]
    fn js_helpers_follow_string_and_boolean_coercion() {
        assert_eq!(js_string(None), "undefined");
        assert_eq!(js_string(Some(&Value::Null)), "null");
        assert_eq!(js_string(Some(&json_number(1))), "1");
        assert_eq!(js_string(Some(&Value::Bool(true))), "true");
        assert_eq!(
            js_string(Some(&serde_json::json!(["a", 1, null]))),
            "a,1,null"
        );
        assert_eq!(
            js_string(Some(&serde_json::json!({ "a": 1 }))),
            "[object Object]"
        );
        assert!(!js_truthy(&Value::Null));
        assert!(!js_truthy(&Value::String(String::new())));
        assert!(!js_truthy(&json_number(0)));
        assert!(js_truthy(&Value::Array(Vec::new())));
    }

    #[test]
    fn encode_uri_component_escapes_everything_but_the_unreserved_set() {
        assert_eq!(encode_uri_component("item.json"), "item.json");
        assert_eq!(encode_uri_component("a b"), "a%20b");
        assert_eq!(encode_uri_component("中文"), "%E4%B8%AD%E6%96%87");
        assert_eq!(encode_uri_component("a-b_c.d!~*'()"), "a-b_c.d!~*'()");
    }

    fn json_number(value: i64) -> Value {
        Value::from(value)
    }
}
