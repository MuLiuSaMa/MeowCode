//! 社区来源（GitCode 收录仓库 `MuLiuSaMa/MeowCode-Plugins`）：列表、详情。
//!
//! 对应 `src/server/marketplace-community.ts` 的 `createCommunitySource`——**只搬读路径**
//! （`list` / `detail`）。`install` 要按树下载写盘并写安装标记，留给 P3。
//!
//! 键序是契约：条目由 `parseItem` 按固定顺序拼出来（`id, type, name, description, category,
//! source, tags, version, entry, entryKind, icon?, requiresEnv?, author?, homepage?, channel`），
//! 列表再在末尾追加 `installed` / `envReady?` / `updateAvailable?`。
//!
//! 与 Node 对齐的四条硬约束：
//! 1. **双层缓存**：内存（TTL 10 分钟，`?refresh=1` 强制失效）+ 磁盘
//!    （`~/.meowcode/.marketplace/community-cache.json`，同周期）。网络失败时过期的内存/磁盘
//!    缓存也要能兜底。
//! 2. **限流重试**：`fetchBytes` 最多 `retries + 1` 次尝试，第 i 次尝试前等 `i * 1500ms`；
//!    403/429 与其它非 2xx 都重试，只有「文件超限」是 `MarketplaceError` 直接抛出不重试。
//! 3. **并发上限 12**：`mapLimited` 只影响时序，不影响结果顺序（按树里的 `item.json` 顺序）。
//! 4. **HTTP 复用 `meow-providers::net`**：`Client::fetch_with_retry` 负责每次尝试的
//!    `x-request-id` / `user-agent` 与响应头超时；社区自己的重试阶梯盖在上面
//!    （`net` 的 `isRetryableStatus` 不含 403、也不重试 404，与 Node 的口径不同）。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use futures_util::StreamExt;
use futures_util::stream;
use meow_providers::net::{
    Client, HttpRequest, NetError, ProxyConfig, RetryOptions, TransportError, resolve_proxy_url,
};
use meow_store::js::trim_js;
use serde_json::{Map, Value};

// 路由层与契约测试都要拿到 `net` 的类型（`Transport` 桩要实现它的 trait），而 `meow-server`
// 自己不依赖 `meow-providers`——从这里再导出一层。
pub use meow_providers::net;

use super::marketplace::{
    Context, Detail, Error, ErrorCode, ListResult, MarketItemType, Result,
    assert_safe_id_community, collapse_js_whitespace, encode_uri_component, env_ready_for, extname,
    install_target, is_safe_id, js_string, js_truthy, marker_file, posix_basename, posix_dirname,
    posix_normalize, read_json_file, read_user_mcp, skill_body, utf16_prefix,
};

// ---------------------------------------------------------------------------
// 常量
// ---------------------------------------------------------------------------

const DEFAULT_OWNER: &str = "MuLiuSaMa";
const DEFAULT_REPO: &str = "MeowCode-Plugins";

/// 单文件大小上限（下载后按字节数校验，超限丢弃报错）。
const MAX_FILE_BYTES: usize = 2 * 1024 * 1024;
/// 每请求超时（`AbortSignal.timeout(FETCH_TIMEOUT_MS)`）。
const FETCH_TIMEOUT_MS: u64 = 15_000;
/// 元数据并发拉取上限（`mapLimited`）。
const MAX_CONCURRENT: usize = 12;
/// 缓存 TTL（内存与磁盘同周期；`?refresh=1` 强制失效）。
const CACHE_TTL_MS: i64 = 10 * 60 * 1000;
/// 限流/瞬时错误重试次数。
const DEFAULT_RETRIES: u32 = 3;
/// 第 i 次重试前的等待（`attempt * 1500`）。
const RETRY_DELAY_MS: u64 = 1_500;

// ---------------------------------------------------------------------------
// 类型
// ---------------------------------------------------------------------------

/// 树里缓存的 blob（详情/图标都按 sha 走 raw 直链）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedBlob {
    pub path: String,
    pub sha: String,
}

/// 一个社区条目：解析后的 `item.json` + 条目目录下的全部 blob。
#[derive(Debug, Clone, PartialEq)]
pub struct CommunityItem {
    pub item: Value,
    pub blobs: Vec<CachedBlob>,
}

/// `createCommunitySource` 的可调项（测试里把仓库换成固定的）。
#[derive(Debug, Clone)]
pub struct CommunityOptions {
    pub owner: String,
    pub repo: String,
    /// 限流/瞬时错误重试次数；0 = 失败不重试。
    pub retries: u32,
}

impl Default for CommunityOptions {
    fn default() -> Self {
        Self {
            owner: DEFAULT_OWNER.to_owned(),
            repo: DEFAULT_REPO.to_owned(),
            retries: DEFAULT_RETRIES,
        }
    }
}

/// `communityMarket.list(ctx, { refresh, officialIds })`。
#[derive(Debug, Clone, Default)]
pub struct ListOptions {
    pub refresh: bool,
    /// 官方 `"<type>:<id>"` 键集；撞名的社区条目被跳过。
    pub official_ids: Option<HashSet<String>>,
}

struct MemoryCache {
    items: Vec<CommunityItem>,
    at_ms: i64,
}

struct DiskCache {
    cached_at: String,
    items: Vec<CommunityItem>,
}

/// 社区市场源。进程内单例（↔ Node 的模块级 `communityMarket`）：内存缓存与图标缓存跨请求共享。
pub struct CommunitySource {
    client: Client,
    owner: String,
    repo: String,
    retries: u32,
    memory: Mutex<Option<MemoryCache>>,
    /// 图标 data URL 缓存：key = blob sha（内容寻址，合并后自动换新）。
    icons: Mutex<HashMap<String, String>>,
}

impl CommunitySource {
    /// 走 `meow-providers::net` 的真实传输。
    ///
    /// 代理：Node 的社区源用的是裸 `fetch(url, { signal })`，**没有** `applyProxy`，
    /// 所以这里钉死 `ProxyMode::Direct`（`resolve_proxy_url` 返回 `None` = 直连）。
    pub fn new() -> Self {
        Self::with_client(default_client(), CommunityOptions::default())
    }

    pub fn with_client(client: Client, options: CommunityOptions) -> Self {
        Self {
            client,
            owner: options.owner,
            repo: options.repo,
            retries: options.retries,
            memory: Mutex::new(None),
            icons: Mutex::new(HashMap::new()),
        }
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

    // ---- 条目加载（内存 → 磁盘 → 网络） -----------------------------------

    async fn load_items(&self, force_refresh: bool, home_dir: &Path) -> Result<Vec<CommunityItem>> {
        if !force_refresh {
            if let Some(items) = self.fresh_memory_items() {
                return Ok(items);
            }
            if let Some(disk) = read_disk_cache(home_dir) {
                if is_fresh_disk(&disk) {
                    self.set_memory(disk.items.clone());
                    return Ok(disk.items);
                }
            }
        }
        match self.fetch_items().await {
            Ok(items) => {
                self.set_memory(items.clone());
                write_disk_cache(home_dir, &items);
                Ok(items)
            }
            Err(error) => {
                // 网络失败：过期的内存/磁盘缓存也比「社区页整个挂掉」好
                if let Some(items) = self.memory_items() {
                    return Ok(items);
                }
                if let Some(disk) = read_disk_cache(home_dir) {
                    self.set_memory(disk.items.clone());
                    return Ok(disk.items);
                }
                Err(error)
            }
        }
    }

    fn memory_items(&self) -> Option<Vec<CommunityItem>> {
        let guard = self
            .memory
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.as_ref().map(|cache| cache.items.clone())
    }

    fn fresh_memory_items(&self) -> Option<Vec<CommunityItem>> {
        let guard = self
            .memory
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard
            .as_ref()
            .filter(|cache| now_ms() - cache.at_ms < CACHE_TTL_MS)
            .map(|cache| cache.items.clone())
    }

    fn set_memory(&self, items: Vec<CommunityItem>) {
        let mut guard = self
            .memory
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = Some(MemoryCache {
            items,
            at_ms: now_ms(),
        });
    }

    async fn fetch_items(&self) -> Result<Vec<CommunityItem>> {
        let tree_text = self.fetch_text(&self.tree_url()).await?;
        // 树 JSON 解析失败会抛到 `loadItems` 的 catch 里（Node 的 V8 报错文案无法复刻，
        // 契约用例不覆盖这条）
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
                        let path = entry.get("path")?.as_str()?;
                        let sha = entry.get("sha")?.as_str()?;
                        Some(CachedBlob {
                            path: path.to_owned(),
                            sha: sha.to_owned(),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();

        // item.json 所在目录即条目目录（<typeDir>/<id>/item.json）
        let blobs = std::sync::Arc::new(blobs);
        let item_blobs: Vec<CachedBlob> = blobs
            .iter()
            .filter(|blob| blob.path.split('/').count() == 3 && blob.path.ends_with("/item.json"))
            .cloned()
            .collect();

        // mapLimited(MAX_CONCURRENT)：并发只影响时序，结果按下标归位
        let fetched = stream::iter(item_blobs.into_iter().map(|blob| {
            let blobs = std::sync::Arc::clone(&blobs);
            async move {
                // 单个条目损坏不拖垮整个列表
                let text = self
                    .fetch_text(&self.raw_url(&blob.sha, "item.json"))
                    .await
                    .ok()?;
                let meta: Value = serde_json::from_str(&text).ok()?;
                parse_item(&meta, &blob.path, &blobs)
            }
        }))
        .buffered(MAX_CONCURRENT)
        .collect::<Vec<Option<CommunityItem>>>()
        .await;

        // 不同目录撞 id/type 时先到先得
        let mut seen: HashSet<String> = HashSet::new();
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

    // ---- 下载（限流重试 + 大小上限） --------------------------------------

    async fn fetch_text(&self, url: &str) -> Result<String> {
        let bytes = self.fetch_bytes(url).await?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    /// `fetchBytes`：最多 `retries + 1` 次尝试，第 i 次尝试前等 `i * 1500ms`。
    async fn fetch_bytes(&self, url: &str) -> Result<Vec<u8>> {
        let mut last_error: Option<String> = None;
        for attempt in 0..=self.retries {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_millis(u64::from(attempt) * RETRY_DELAY_MS))
                    .await;
            }
            match self.fetch_once(url).await {
                Ok(bytes) => return Ok(bytes),
                // 大小超限直接抛出，不重试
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

    /// 一次尝试。`attempts: 1` = `net` 层不自己重试，状态码与退避完全由上面的阶梯决定。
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
            timeout_ms: FETCH_TIMEOUT_MS,
        };
        let response = self
            .client
            .fetch_with_retry(&request, &options, None)
            .await
            .map_err(|error| FetchFailure::Retryable(describe_net_error(&error)))?;
        // GitCode 限流以 403/429 表现：退避重试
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
        if bytes.len() > MAX_FILE_BYTES {
            return Err(FetchFailure::TooLarge);
        }
        Ok(bytes)
    }

    // ---- 安装状态 ----------------------------------------------------------

    /// `isInstalled`：mcp 看 `mcp.json`，其余 `fs.stat(installTarget)`。
    /// `installTarget` 的 `assertSafeId` 抛错被 Node 的 try/catch 吞掉 → 非法 id 只是「没装」。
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
        Ok(std::fs::metadata(install_target(item_type, &id, ctx)).is_ok())
    }

    /// 安装标记里记的 `version`（没有标记 / 没有 version 字段都是 `undefined`）。
    fn read_marker_version(
        &self,
        item_type: &str,
        id: &str,
        ctx: &Context,
    ) -> Result<Option<String>> {
        assert_safe_id_community(id)?;
        let marker = read_json_file(&marker_file(item_type, id, ctx)).map_err(Error::Other)?;
        Ok(marker.and_then(|value| {
            value
                .get("version")
                .and_then(Value::as_str)
                .map(str::to_owned)
        }))
    }

    // ---- 图标 --------------------------------------------------------------

    async fn icon_data_url(&self, entry: &CommunityItem) -> Result<Option<String>> {
        let Some(icon) = entry.item.get("icon").filter(|value| js_truthy(value)) else {
            return Ok(None);
        };
        let icon = js_string(Some(icon));
        let item_type = entry.item.get("type").and_then(Value::as_str);
        let id = js_string(entry.item.get("id"));
        let dir = item_type.and_then(MarketItemType::parse).map_or_else(
            || js_string(entry.item.get("type")),
            |ty| ty.dir_name().to_owned(),
        );
        let icon_path = format!("{dir}/{id}/{icon}");
        assert_contained_path(&icon_path, &dir, &id)?;
        let Some(blob) = entry.blobs.iter().find(|blob| blob.path == icon_path) else {
            return Ok(None);
        };
        if let Some(cached) = self
            .icons
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&blob.sha)
        {
            return Ok(Some(cached.clone()));
        }
        let Ok(bytes) = self
            .fetch_bytes(&self.raw_url(&blob.sha, posix_basename(&icon_path)))
            .await
        else {
            return Ok(None);
        };
        let url = format!(
            "data:{};base64,{}",
            community_icon_mime(&extname(&icon_path).to_lowercase()),
            STANDARD.encode(&bytes)
        );
        self.icons
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(blob.sha.clone(), url.clone());
        Ok(Some(url))
    }

    /// 单个已安装社区插件的图标字节（启动修复 / 安装器用；只取这一条的 icon，
    /// 不把整个社区条目的图标都拉一遍）。
    pub async fn plugin_icon(&self, id: &str, ctx: &Context) -> Result<Option<(String, Vec<u8>)>> {
        if !is_safe_id(id) {
            return Ok(None);
        }
        let items = self.load_items(false, &ctx.home_dir).await?;
        let Some(entry) = items.iter().find(|entry| {
            entry.item.get("type").and_then(Value::as_str) == Some("plugin")
                && entry.item.get("id").and_then(Value::as_str) == Some(id)
        }) else {
            return Ok(None);
        };
        let Some(icon_name) = entry
            .item
            .get("icon")
            .filter(|value| js_truthy(value))
            .map(|value| js_string(Some(value)))
        else {
            return Ok(None);
        };
        let Some(url) = self.icon_data_url(entry).await? else {
            return Ok(None);
        };
        let Some(bytes) = meow_store::icon::decode_data_url(&url) else {
            return Ok(None);
        };
        Ok(Some((icon_name, bytes)))
    }

    // ---- 对外 --------------------------------------------------------------

    /// 社区条目列表：installed/envReady/updateAvailable + 图标 dataUrl 表（key = `"<type>:<id>"`）。
    pub async fn list(&self, ctx: &Context, options: &ListOptions) -> Result<ListResult> {
        let items = self.load_items(options.refresh, &ctx.home_dir).await?;
        let visible: Vec<CommunityItem> = items
            .into_iter()
            .filter(|entry| {
                options.official_ids.as_ref().is_none_or(|ids| {
                    !ids.contains(&format!(
                        "{}:{}",
                        js_string(entry.item.get("type")),
                        js_string(entry.item.get("id"))
                    ))
                })
            })
            .collect();

        let mut entries = Vec::with_capacity(visible.len());
        let mut installed_plugins: HashSet<String> = HashSet::new();
        for entry in &visible {
            let installed = self.is_installed(&entry.item, ctx)?;
            if installed && entry.item.get("type").and_then(Value::as_str) == Some("plugin") {
                installed_plugins.insert(js_string(entry.item.get("id")));
            }
            let env_ready = env_ready_for(&entry.item)?;
            // 更新比对：安装标记里记的 version 与远端不同（MCP 同样适用，重装=覆盖配置）
            let installed_version = if installed {
                self.read_marker_version(
                    js_string(entry.item.get("type")).as_str(),
                    &js_string(entry.item.get("id")),
                    ctx,
                )?
            } else {
                None
            };
            let update_available = installed_version.is_some()
                && installed_version.as_deref()
                    != entry.item.get("version").and_then(Value::as_str);

            let mut value = entry.item.clone();
            let Value::Object(map) = &mut value else {
                entries.push(value);
                continue;
            };
            map.insert("installed".to_owned(), Value::Bool(installed));
            if let Some(ready) = env_ready {
                map.insert("envReady".to_owned(), Value::Bool(ready));
            }
            if update_available {
                map.insert("updateAvailable".to_owned(), Value::Bool(true));
            }
            entries.push(value);
        }

        let mut icons = Map::new();
        for entry in &visible {
            if !entry.item.get("icon").is_some_and(js_truthy) {
                continue;
            }
            let key = format!(
                "{}:{}",
                js_string(entry.item.get("type")),
                js_string(entry.item.get("id"))
            );
            if let Some(url) = self.icon_data_url(entry).await? {
                // 已安装插件的图标落到本地 sidecar：老版本安装的插件没有图标文件，
                // 打开社区列表时顺手补齐；插件宿主监听到文件变化会重载描述符。
                let id = js_string(entry.item.get("id"));
                if installed_plugins.contains(&id)
                    && let Some(bytes) = meow_store::icon::decode_data_url(&url)
                {
                    meow_store::icon::write_plugin_icon(
                        &ctx.meow_root().join("plugins"),
                        &id,
                        &js_string(entry.item.get("icon")),
                        &bytes,
                    );
                }
                icons.insert(key, Value::String(url));
            }
        }
        Ok(ListResult { entries, icons })
    }

    /// 详情：技能 → SKILL.md 正文（raw 直链）；插件/MCP → 仅条目。
    pub async fn detail(
        &self,
        id: &str,
        item_type: MarketItemType,
        ctx: &Context,
    ) -> Result<Detail> {
        assert_safe_id_community(id)?;
        let items = self.load_items(false, &ctx.home_dir).await?;
        let entry = items.iter().find(|candidate| {
            candidate.item.get("id").and_then(Value::as_str) == Some(id)
                && candidate.item.get("type").and_then(Value::as_str) == Some(item_type.as_str())
        });
        let Some(entry) = entry else {
            return Err(Error::marketplace(
                ErrorCode::NotFound,
                format!("community item not found: {}/{id}", item_type.as_str()),
            ));
        };
        if item_type == MarketItemType::Skill {
            let wanted = format!("skills/{id}/SKILL.md");
            if let Some(blob) = entry.blobs.iter().find(|blob| blob.path == wanted) {
                return Ok(
                    match self.fetch_text(&self.raw_url(&blob.sha, "SKILL.md")).await {
                        Ok(text) => Detail {
                            item: entry.item.clone(),
                            detail: Some(skill_body(&text)),
                        },
                        Err(_) => Detail {
                            item: entry.item.clone(),
                            detail: None,
                        },
                    },
                );
            }
        }
        Ok(Detail {
            item: entry.item.clone(),
            detail: None,
        })
    }
}

impl Default for CommunitySource {
    fn default() -> Self {
        Self::new()
    }
}

enum FetchFailure {
    /// 限流 / 非 2xx / 传输失败：进重试阶梯，最后一次的文案就是抛出去的文案。
    Retryable(String),
    /// 超过 `MAX_FILE_BYTES`：`MarketplaceError` 直接抛，不重试。
    TooLarge,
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

/// `parseItem`：`item.json` + 所在目录 + 整棵树 → 社区条目（`null` = 跳过这条）。
fn parse_item(meta: &Value, item_json_path: &str, blobs: &[CachedBlob]) -> Option<CommunityItem> {
    let dir = posix_dirname(item_json_path); // <typeDir>/<id>
    let segments: Vec<&str> = dir.split('/').collect();
    if segments.len() != 2 {
        return None;
    }
    let (dir_type, raw_id) = (segments[0], segments[1]);
    let item_type = MarketItemType::from_dir_name(dir_type)?;
    // 目录与声明不一致
    if let Some(declared) = meta.get("type").and_then(Value::as_str) {
        if declared != item_type.as_str() {
            return None;
        }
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

    // 技能必须带 SKILL.md；插件必须带 <id>.ts；MCP 必须带 server 配置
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
    // mcp 专用：`requiresEnv` 为 undefined 时 Node 的对象里留着这个键，但 JSON.stringify 会省略
    if item_type == MarketItemType::Mcp {
        if let Some(requires_env) = requires_env {
            map.insert("requiresEnv".to_owned(), Value::Array(requires_env));
        }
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

/// `typeof x === "string" && x.trim() ? x.trim() : undefined`
fn trimmed_string(value: Option<&Value>) -> Option<String> {
    match value {
        Some(Value::String(text)) if !trim_js(text).is_empty() => Some(trim_js(text).to_owned()),
        _ => None,
    }
}

/// 社区图标 MIME 表（比官方多 jpg / jpeg / gif / webp）。
fn community_icon_mime(ext: &str) -> &'static str {
    match ext {
        ".svg" => "image/svg+xml",
        ".png" => "image/png",
        ".jpg" | ".jpeg" => "image/jpeg",
        ".gif" => "image/gif",
        ".webp" => "image/webp",
        _ => "application/octet-stream",
    }
}

fn describe_net_error(error: &NetError) -> String {
    match error {
        // `AbortSignal.timeout()` 的 DOMException 文案
        NetError::ResponseTimeout { .. } => "The operation was aborted due to timeout".to_owned(),
        other => other.to_string(),
    }
}

/// 默认真实传输：直连（Node 的社区源不做代理）。
fn default_client() -> Client {
    let proxy = resolve_proxy_url(
        &ProxyConfig::default(),
        &|name| std::env::var(name).ok(),
        None,
    );
    match meow_providers::net::ReqwestTransport::new(proxy.as_deref()) {
        Ok(transport) => Client::new(std::sync::Arc::new(transport)),
        Err(_) => Client::new(std::sync::Arc::new(UnusableTransport)),
    }
}

/// `ReqwestTransport` 构造失败（只有代理地址非法才会）时的占位：任何请求都当传输失败。
struct UnusableTransport;

impl meow_providers::net::Transport for UnusableTransport {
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

// ---------------------------------------------------------------------------
// 磁盘缓存
// ---------------------------------------------------------------------------

fn disk_cache_path(home_dir: &Path) -> PathBuf {
    home_dir
        .join(".meowcode")
        .join(".marketplace")
        .join("community-cache.json")
}

/// `readDiskCache`：缺失 / 损坏 / 形状不对都回 `None`。
fn read_disk_cache(home_dir: &Path) -> Option<DiskCache> {
    let parsed = read_json_file(&disk_cache_path(home_dir)).ok().flatten()?;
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
    Some(DiskCache { cached_at, items })
}

/// `Date.now() - new Date(cachedAt).getTime() < CACHE_TTL_MS`；`cachedAt` 解析不了就是 NaN → 不新鲜。
fn is_fresh_disk(disk: &DiskCache) -> bool {
    parse_iso_ms(&disk.cached_at).is_some_and(|at| now_ms() - at < CACHE_TTL_MS)
}

/// `writeDiskCache`：原子写（同目录 tmp + rename）；失败不影响主流程。
fn write_disk_cache(home_dir: &Path, items: &[CommunityItem]) {
    let path = disk_cache_path(home_dir);
    let payload = Value::Object({
        let mut map = Map::new();
        map.insert("cachedAt".to_owned(), Value::String(iso_string(now_ms())));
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
    let Ok(text) = serde_json::to_string(&payload) else {
        return;
    };
    if let Some(parent) = path.parent() {
        if std::fs::create_dir_all(parent).is_err() {
            return;
        }
    }
    let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    if std::fs::write(&tmp, text).is_err() {
        return;
    }
    if std::fs::rename(&tmp, &path).is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
}

// ---------------------------------------------------------------------------
// 时间：只用 ISO 串与毫秒时间戳，不引日期库
// ---------------------------------------------------------------------------

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as i64)
}

/// `new Date().toISOString()`——契约测试用它替换 fixtures 里的 `<now>` 占位符
/// （磁盘缓存的 `cachedAt` 必须是新鲜的才能命中，而 fixtures 是死的）。
pub fn current_iso() -> String {
    iso_string(now_ms())
}

/// `new Date(ms).toISOString()`
fn iso_string(ms: i64) -> String {
    let days = ms.div_euclid(86_400_000);
    let rest = ms.rem_euclid(86_400_000);
    let (year, month, day) = civil_from_days(days);
    let hour = rest / 3_600_000;
    let minute = (rest / 60_000) % 60;
    let second = (rest / 1_000) % 60;
    let milli = rest % 1_000;
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{milli:03}Z")
}

/// Howard Hinnant 的 `civil_from_days`：Unix 纪元天数 → 公历年/月/日。
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (if month <= 2 { year + 1 } else { year }, month, day)
}

/// `new Date(text).getTime()` 的 ISO 8601 子集；解析不了返回 `None`（Node 给 NaN）。
fn parse_iso_ms(text: &str) -> Option<i64> {
    let bytes = text.as_bytes();
    if bytes.len() < 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return None;
    }
    let year: i64 = text[0..4].parse().ok()?;
    let month: i64 = text[5..7].parse().ok()?;
    let day: i64 = text[8..10].parse().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let mut ms = days_from_civil(year, month, day) * 86_400_000;
    if bytes.len() == 10 {
        return Some(ms);
    }
    if bytes[10] != b'T' && bytes[10] != b' ' {
        return None;
    }
    let rest = &text[11..];
    let (clock, zone) = split_zone(rest)?;
    let mut parts = clock.split(':');
    let hour: i64 = parts.next()?.parse().ok()?;
    let minute: i64 = parts.next()?.parse().ok()?;
    let seconds_part = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let (second_text, fraction_text) = match seconds_part.split_once('.') {
        Some((second, fraction)) => (second, Some(fraction)),
        None => (seconds_part, None),
    };
    let second: i64 = second_text.parse().ok()?;
    let milli: i64 = match fraction_text {
        None => 0,
        Some(fraction) => {
            if fraction.is_empty() || !fraction.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let mut digits = fraction.to_owned();
            digits.truncate(3);
            while digits.len() < 3 {
                digits.push('0');
            }
            digits.parse().ok()?
        }
    };
    if !(0..=23).contains(&hour) || !(0..=59).contains(&minute) || !(0..=60).contains(&second) {
        return None;
    }
    ms += hour * 3_600_000 + minute * 60_000 + second * 1_000 + milli;
    let offset_minutes = match zone {
        "Z" | "z" => 0,
        other => {
            let sign = match other.as_bytes().first()? {
                b'+' => 1,
                b'-' => -1,
                _ => return None,
            };
            let (hh, mm) = other[1..].split_once(':')?;
            let hh: i64 = hh.parse().ok()?;
            let mm: i64 = mm.parse().ok()?;
            sign * (hh * 60 + mm)
        }
    };
    Some(ms - offset_minutes * 60_000)
}

fn split_zone(rest: &str) -> Option<(&str, &str)> {
    if let Some(stripped) = rest.strip_suffix(['Z', 'z']) {
        return Some((stripped, "Z"));
    }
    // `+08:00` / `-05:00`：从右往左找符号（时间部分里不会出现）
    let index = rest.rfind(['+', '-'])?;
    Some((&rest[..index], &rest[index..]))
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

#[cfg(test)]
mod tests {
    use super::*;
    use meow_store::js::utf16_len;

    #[test]
    fn iso_round_trips_through_the_date_helpers() {
        assert_eq!(iso_string(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(iso_string(1_767_225_600_123), "2026-01-01T00:00:00.123Z");
        assert_eq!(parse_iso_ms("1970-01-01T00:00:00.000Z"), Some(0));
        assert_eq!(
            parse_iso_ms("2026-01-01T00:00:00.123Z"),
            Some(1_767_225_600_123)
        );
        assert_eq!(parse_iso_ms("2026-01-01"), Some(1_767_225_600_000));
        assert_eq!(
            parse_iso_ms("2026-01-01T08:00:00+08:00"),
            Some(1_767_225_600_000)
        );
        // 不带时区标识的日期时间：Node 按**本地时区**解析，两边必然不同，这里统一当解析不了
        // （→ 缓存视为过期）。缓存文件只由 `writeDiskCache` 写，永远带 `Z`。
        assert_eq!(parse_iso_ms("2026-01-01T00:00:00"), None);
        assert_eq!(parse_iso_ms("not a date"), None);
        assert_eq!(parse_iso_ms("2026-13-01T00:00:00Z"), None);
    }

    #[test]
    fn contained_paths_reject_traversal() {
        assert!(assert_contained_path("skills/demo/icon.svg", "skills", "demo").is_ok());
        assert!(assert_contained_path("skills/demo", "skills", "demo").is_ok());
        assert!(assert_contained_path("skills/demo/../other/x", "skills", "demo").is_err());
        assert!(assert_contained_path("skills/other/icon.svg", "skills", "demo").is_err());
    }

    #[test]
    fn parse_item_builds_the_node_key_order() {
        let blobs = vec![
            CachedBlob {
                path: "skills/demo/item.json".into(),
                sha: "s0".into(),
            },
            CachedBlob {
                path: "skills/demo/SKILL.md".into(),
                sha: "s1".into(),
            },
        ];
        let meta = serde_json::json!({
            "name": "  社区技能  ",
            "description": "  多行\n描述  ",
            "category": "效率提升",
            "tags": ["a", 1, "b", "c", "d", "e"],
            "version": " 1.2.3 ",
            "icon": "assets/icon.svg",
            "author": " someone ",
        });
        let parsed = parse_item(&meta, "skills/demo/item.json", &blobs).expect("valid item");
        let keys: Vec<&str> = parsed
            .item
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            keys,
            vec![
                "id",
                "type",
                "name",
                "description",
                "category",
                "source",
                "tags",
                "version",
                "entry",
                "entryKind",
                "icon",
                "author",
                "channel"
            ]
        );
        assert_eq!(parsed.item["name"], "社区技能");
        assert_eq!(parsed.item["description"], "多行 描述");
        assert_eq!(parsed.item["tags"], serde_json::json!(["a", "b", "c", "d"]));
        assert_eq!(parsed.item["version"], "1.2.3");
        assert_eq!(parsed.item["icon"], "icon.svg");
        assert_eq!(parsed.item["entry"], "skills/demo");
        assert_eq!(parsed.item["entryKind"], "dir");
        assert_eq!(parsed.blobs.len(), 2);
    }

    #[test]
    fn parse_item_skips_broken_entries() {
        let blobs = vec![CachedBlob {
            path: "skills/broken/item.json".into(),
            sha: "s0".into(),
        }];
        // 技能缺 SKILL.md
        assert!(parse_item(&serde_json::json!({}), "skills/broken/item.json", &blobs).is_none());
        // 目录与声明不一致
        let blobs = vec![
            CachedBlob {
                path: "skills/x/item.json".into(),
                sha: "s0".into(),
            },
            CachedBlob {
                path: "skills/x/SKILL.md".into(),
                sha: "s1".into(),
            },
        ];
        assert!(
            parse_item(
                &serde_json::json!({ "type": "mcp" }),
                "skills/x/item.json",
                &blobs
            )
            .is_none()
        );
        // 非法 id
        assert!(parse_item(&serde_json::json!({}), "skills/Bad_ID/item.json", &[]).is_none());
        // mcp 缺 server
        assert!(parse_item(&serde_json::json!({}), "mcp/x/item.json", &[]).is_none());
        // 不是两层目录
        assert!(parse_item(&serde_json::json!({}), "a/b/c/item.json", &[]).is_none());
    }

    #[test]
    fn mcp_items_only_carry_requires_env_when_declared() {
        let blobs = vec![CachedBlob {
            path: "mcp/x/item.json".into(),
            sha: "s0".into(),
        }];
        let without = parse_item(
            &serde_json::json!({ "server": { "url": "https://x" } }),
            "mcp/x/item.json",
            &blobs,
        )
        .unwrap();
        assert!(without.item.get("requiresEnv").is_none());
        let with = parse_item(
            &serde_json::json!({ "server": { "url": "https://x" }, "requiresEnv": ["A", 1] }),
            "mcp/x/item.json",
            &blobs,
        )
        .unwrap();
        assert_eq!(with.item["requiresEnv"], serde_json::json!(["A"]));
        // 技能不带 requiresEnv
        let skill_blobs = vec![
            CachedBlob {
                path: "skills/x/item.json".into(),
                sha: "s0".into(),
            },
            CachedBlob {
                path: "skills/x/SKILL.md".into(),
                sha: "s1".into(),
            },
        ];
        let skill = parse_item(
            &serde_json::json!({ "requiresEnv": ["A"] }),
            "skills/x/item.json",
            &skill_blobs,
        )
        .unwrap();
        assert!(skill.item.get("requiresEnv").is_none());
    }

    #[test]
    fn empty_description_falls_back_to_the_placeholder() {
        let blobs = vec![
            CachedBlob {
                path: "skills/x/item.json".into(),
                sha: "s0".into(),
            },
            CachedBlob {
                path: "skills/x/SKILL.md".into(),
                sha: "s1".into(),
            },
        ];
        let parsed = parse_item(
            &serde_json::json!({ "description": "   " }),
            "skills/x/item.json",
            &blobs,
        )
        .unwrap();
        assert_eq!(parsed.item["description"], "x（社区条目）");
        // 240 个 UTF-16 码元截断
        let long = parse_item(
            &serde_json::json!({ "description": "y".repeat(300) }),
            "skills/x/item.json",
            &blobs,
        )
        .unwrap();
        assert_eq!(utf16_len(long.item["description"].as_str().unwrap()), 240);
    }

    #[test]
    fn community_icon_mime_covers_more_extensions_than_the_official_table() {
        assert_eq!(community_icon_mime(".svg"), "image/svg+xml");
        assert_eq!(community_icon_mime(".jpg"), "image/jpeg");
        assert_eq!(community_icon_mime(".jpeg"), "image/jpeg");
        assert_eq!(community_icon_mime(".gif"), "image/gif");
        assert_eq!(community_icon_mime(".webp"), "image/webp");
        assert_eq!(community_icon_mime(".ico"), "application/octet-stream");
    }
}
