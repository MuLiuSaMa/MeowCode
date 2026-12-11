//! 插件注册表的两条只读路由：`GET /plugins`（↔ `src/server/server.ts:3726`）与
//! `GET /marketplace/mine`（↔ `:4438`）。
//!
//! 两条路由在 Node 里都是「内存快照 + 磁盘 join」。这里把**磁盘可复现**的部分逐字段搬过来，
//! **纯内存态**的字段按 Node 空状态的形状返回（缺省 / `{}` / 省略可选键），不猜、不编。
//!
//! # `GET /plugins` 每个字段的来源
//!
//! | 字段 | Node 来源 | 本模块 |
//! |---|---|---|
//! | `plugins` | `pluginSystem.descriptors()` = 最后一次 `loadPlugins` 的数组 | 磁盘重扫（[`load_plugins_readonly`]），顺序逐条对齐（被遮蔽项在前，其余按 source 降序 + `localeCompare`） |
//! | `plugins[].ui` | `detectPluginUi` / `clientDescriptor`：`ui/index.html`、`ui/client.js` + mtime/ctime/size 指纹 | 照做（[`descriptor_with_ui`]） |
//! | `plugins[].toolNames/commandNames/hookEvents` | jiti 执行插件工厂后的 `PluginRegistry` 内存态 | 省略（Node 对无贡献的插件也省略这三个键；工厂异常时 Node 会多出 `error`，这里没有） |
//! | `errors` | `loadPlugins` 收集的 manifest 错误 | 照做 |
//! | `mcp` | `McpManager.statuses()`：连接状态全在进程内存 | 只回**磁盘 + 环境可确定**的 `unconfigured`（见 [`mcp_statuses`]），其余 server 不出现 |
//! | `mcpErrors` | `readMcpConfig` 的坏文件告警 | 照做（文案见 [`meow_mcp::read_mcp_config`] 的已知偏差） |
//! | `commands` | markdown 命令（磁盘）+ `registry.listCommands()`（内存） | 只回 markdown 部分（`ContributionRegistry::new()` 为空） |
//!
//! # `GET /marketplace/mine` 的 join
//!
//! `mineList`（manual 标记 × 实际存在状态）全在磁盘上，照做；随后 join
//! `descriptors()`（同 `/plugins`）与 `mcp.statuses()`（同 `/plugins` 的口径）。
//! 首次请求前 Node 会跑一次 `backfillSkillMarkers`（给旧版导入、没有标记的技能补写
//! manual 标记）——这是路由的可观察语义，照做，但只写 `<home>/.meowcode/.marketplace/`。
//!
//! # 明确未做（原因）
//!
//! - **插件工厂的执行**：`toolNames` / `commandNames` / `hookEvents` / 工厂异常 / 代码式
//!   斜杠命令都要 jiti 跑插件代码，Rust 没有这层。
//! - **MCP 连接**：`ready` / `failed` / `needs_auth` / `connecting` 是 `McpManager` 的连接结果。
//! - **内置插件根的定位**：内置插件的 displayName / description / iconUrl 已由
//!   [`crate::builtin_meta`] 提供，但内置根目录仍只有注入 `MEOWCODE_BUILTIN_PLUGINS_DIR`
//!   时才发现（旁路进程没有 Node 的 dist 基点）。
//! - **坏 JSON 的 V8 文案**：`readUserMcp` / manual 标记解析失败时回 400 `invalid_request`，
//!   状态码与错误码一致，message 是 serde 的文案（Node 是 V8 原文）。
//!
//! # 时序
//!
//! Node 的 `descriptors()` / `commandIndex` 是启动或上次 reload 的快照；这里每请求重扫磁盘
//! （与 `/skills`、`/plugin-ui` 同一口径）。运行中新建/修改插件或命令文件时 Rust 会更早看到，
//! 直到 Node reload 前两边可能不同；测试与启动后的稳态两边一致。
//!
//! 键序（`JSON.stringify` 的插入序）是契约：描述符来自 `load_plugins_readonly` 的有序 Map，
//! 其余响应体一律按 Node 对象字面量的赋值顺序装进 `Map`。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use meow_marketplace::install::{resolve_from, write_json_atomic};
use meow_marketplace::marketplace::{
    Context, Error as MarketplaceError, MarketItemType, is_safe_id, js_truthy, read_json_file,
    read_user_mcp,
};
use meow_mcp::{McpServerState, ServerStatus, read_mcp_config, unresolved_env_vars};
use meow_plugin::{
    ContributionRegistry, LoadOptions, PluginDescriptor, PluginSource, PluginsConfig,
    command_roots, discover_markdown_commands, iso_now, load_plugins_readonly, merge_commands,
};
use meow_protocol::ErrorBody;
use meow_store::harness_document::js_f64_string;
use meow_store::js::mtime_ms;
use meow_store::skills::{DiscoverOptions, SkillRoot, SkillSource, discover_skills};
use serde_json::{Map, Value};

use crate::builtin_meta::{builtin_capabilities, builtin_meta, icon_svg_to_data_url};
use crate::{AppState, json_response};

// ---------------------------------------------------------------------------
// GET /plugins
// ---------------------------------------------------------------------------

/// `GET /plugins` → `{ plugins, errors, mcp, mcpErrors, commands }`。
///
/// 薄 Node 插件宿主在线时以它的注册表为准：禁用列表、命令索引与 MCP 连接状态都在宿主
/// 进程的内存里，Rust 的磁盘重建只是宿主不可达时的兜底。
pub async fn plugins_overview(State(state): State<AppState>) -> Response {
    if let Some(response) = crate::routes::peer_passthrough_async("GET", "/plugins", None).await {
        return response;
    }
    let workspace = state.inner.workspace.clone();
    let home_dir = state.inner.home_dir.clone();
    let built =
        tokio::task::spawn_blocking(move || build_plugins_overview(&workspace, &home_dir)).await;
    match built {
        // 这条分支自身不抛错（读盘失败都按「没有」处理）；任务失败只可能是 panic
        Ok(body) => json_response(StatusCode::OK, &body),
        Err(error) => invalid_request(error),
    }
}

fn build_plugins_overview(workspace: &Path, home_dir: &Path) -> Value {
    let loaded = load_plugins(workspace, home_dir);
    let plugins: Vec<Value> = loaded.descriptors.iter().map(descriptor_with_ui).collect();
    let errors: Vec<Value> = loaded.errors.iter().map(|error| error.to_json()).collect();
    let (mcp, mcp_errors) = mcp_statuses(workspace, home_dir);

    // `commandIndex.commands()`：markdown（磁盘）在前，插件命令（内存）在后。
    // 没有执行插件 → 空 registry，只出 markdown 部分。
    let markdown = discover_markdown_commands(&command_roots(workspace, home_dir));
    let mut commands = merge_commands(&markdown, &ContributionRegistry::new());
    // 插件命令（`registerCommand`）排在 markdown 之后：没执行插件时由内置插件的
    // 静态能力表补上（`commandIndex.commands()` 的 `source` 是 `plugin:<id>`）。
    for descriptor in &loaded.descriptors {
        if descriptor.source() != PluginSource::Builtin || !descriptor.enabled() {
            continue;
        }
        let Some(capabilities) = builtin_capabilities(descriptor.id()) else {
            continue;
        };
        for (name, description) in capabilities.commands {
            let mut command = Map::new();
            command.insert("name".to_owned(), Value::String((*name).to_owned()));
            command.insert(
                "description".to_owned(),
                Value::String((*description).to_owned()),
            );
            command.insert(
                "source".to_owned(),
                Value::String(format!("plugin:{}", descriptor.id())),
            );
            commands.push(Value::Object(command));
        }
    }

    let mut body = Map::new();
    body.insert("plugins".to_owned(), Value::Array(plugins));
    body.insert("errors".to_owned(), Value::Array(errors));
    body.insert("mcp".to_owned(), mcp);
    body.insert("mcpErrors".to_owned(), mcp_errors);
    body.insert("commands".to_owned(), Value::Array(commands));
    Value::Object(body)
}

/// 与 `/plugin-ui` / `hooks_config` 同一份磁盘语义；禁用清单来自 `MEOWCODE_PLUGINS`。
fn load_plugins(workspace: &Path, home_dir: &Path) -> meow_plugin::LoadedPlugins {
    let disabled = PluginsConfig::from_env().disabled;
    let builtin_dir = builtin_plugins_dir();
    load_plugins_readonly(&LoadOptions {
        workspace,
        home_dir,
        builtin_dir: &builtin_dir,
        disabled: &disabled,
    })
}

/// Node 的 `builtinPluginsDir()` = `MEOWCODE_BUILTIN_PLUGINS_DIR || <dist>/plugins/builtin`。
///
/// 旁路进程没有 Node 的 dist 基点（可执行文件在 `resources/agent-server-rust/`，Node 的
/// `dist/plugins` 在 `resources/agent-server/`），只有环境变量覆盖时才发现内置插件；未注入时
/// 该来源为空——与 `routes_plugins.rs` 的 `/plugin-ui` 同一口径。主路接管 `/plugins` 前需要
/// 给旁路注入这个变量，否则三个内置插件不在列表里。
fn builtin_plugins_dir() -> PathBuf {
    std::env::var("MEOWCODE_BUILTIN_PLUGINS_DIR")
        .ok()
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_default()
}

/// 描述符 + `ui`（↔ `loadPlugins` 里 `if (!descriptor.enabled) continue` 之后的两段探测）。
///
/// `ui` 只在启用且没有 manifest 错误时探测（工厂异常在 Node 里发生在 `ui` 之后，本层没有
/// 工厂，所以 `error` 只可能是 manifest 错误）。
fn descriptor_with_ui(descriptor: &PluginDescriptor) -> Value {
    let mut json = descriptor_json(descriptor);
    fill_builtin_meta(descriptor, &mut json);
    fill_builtin_capabilities(descriptor, &mut json);
    if !descriptor.enabled() || descriptor.error().is_some() {
        return json;
    }
    let Some(plugin_dir) = descriptor.path().parent() else {
        return json;
    };
    let panel = panel_descriptor(plugin_dir);
    let client = descriptor
        .manifest()
        .and_then(|manifest| client_descriptor(manifest, plugin_dir));
    if panel.is_none() && client.is_none() {
        return json;
    }
    let mut ui = Map::new();
    if let Some(panel) = panel {
        ui.insert("panel".to_owned(), panel);
    }
    if let Some(client) = client {
        ui.insert("client".to_owned(), client);
    }
    if let Value::Object(fields) = &mut json {
        // `descriptor.ui = {...}` 发生在 push 之后，键追加在末尾。
        fields.insert("ui".to_owned(), Value::Object(ui));
    }
    json
}

/// 内置插件补 `displayName` / `description` / `iconUrl`（↔ `loader.ts` 主循环里的
/// `if (item.source === "builtin")` 分支）。
///
/// 键序必须与 Node 一致：三段紧跟在 `enabled` 之后、其余字段之前。
fn fill_builtin_meta(descriptor: &PluginDescriptor, json: &mut Value) {
    if descriptor.source() != PluginSource::Builtin {
        return;
    }
    let Some(meta) = builtin_meta(descriptor.id()) else {
        return;
    };
    let Some(fields) = json.as_object_mut() else {
        return;
    };
    let icon_url = icon_svg_to_data_url(meta.icon_svg);
    let mut filled = Map::new();
    for (key, value) in std::mem::take(fields) {
        let after_enabled = key == "enabled";
        filled.insert(key, value);
        if after_enabled {
            filled.insert(
                "displayName".to_owned(),
                Value::String(meta.display_name.to_owned()),
            );
            filled.insert(
                "description".to_owned(),
                Value::String(meta.description.to_owned()),
            );
            filled.insert("iconUrl".to_owned(), Value::String(icon_url.clone()));
        }
    }
    *fields = filled;
}

/// 描述符 JSON 的归一化：`meow-plugin` 对 `manifest.name: ""` 会写 `displayName: ""`，
/// Node 的 `if (manifest.name)` 把空串当假值、直接不写。空串只可能来自 manifest（文件头
/// 注释的正则要求至少一个字符），所以这里按 Node 的口径删掉这个键。
fn descriptor_json(descriptor: &PluginDescriptor) -> Value {
    let mut json = descriptor.to_json().clone();
    if matches!(json.get("displayName").and_then(Value::as_str), Some("")) {
        if let Value::Object(fields) = &mut json {
            fields.remove("displayName");
        }
    }
    json
}

/// 描述符的能力字段：`toolNames` / `commandNames` / `hookEvents`（只在非空时出现，
/// 键序即 `registry.listDescriptors()` 的展开序）。
fn fill_builtin_capabilities(descriptor: &PluginDescriptor, json: &mut Value) {
    if descriptor.source() != PluginSource::Builtin {
        return;
    }
    let Some(capabilities) = builtin_capabilities(descriptor.id()) else {
        return;
    };
    let Some(fields) = json.as_object_mut() else {
        return;
    };
    for (key, values) in [
        ("toolNames", capabilities.tool_names),
        ("commandNames", capabilities.command_names),
        ("hookEvents", capabilities.hook_events),
    ] {
        if values.is_empty() {
            continue;
        }
        fields.insert(
            key.to_owned(),
            Value::Array(
                values
                    .iter()
                    .map(|value| Value::String((*value).to_owned()))
                    .collect(),
            ),
        );
    }
}

/// `detectPluginUi(entryFile)`：`<插件目录>/ui/index.html` 是文件 → `{ title, entry }`。
///
/// `title` 是**入口文件所在目录**的名字：目录型插件即插件 id；单文件插件即 `plugins` 根本身
/// （Node 原样如此，别去「修正」）。
fn panel_descriptor(plugin_dir: &Path) -> Option<Value> {
    if !meow_plugin::paths::is_file(&plugin_dir.join("ui").join("index.html")) {
        return None;
    }
    let title = plugin_dir
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut panel = Map::new();
    panel.insert("title".to_owned(), Value::String(title));
    panel.insert("entry".to_owned(), Value::String("index.html".to_owned()));
    Some(Value::Object(panel))
}

/// `clientDescriptor(manifest, pluginDir)`：`client` 入口 + 文件指纹 `rev`。
///
/// `rev` 拼的是 `${entry}:${mtimeMs}:${ctimeMs}:${size}:${version}:${permissions}`；`mtimeMs`
/// 用 `meow_store::js::mtime_ms`（与 Node 同一个 `秒*1e3 + 纳秒/1e6` 算式），字符串化用
/// ECMA `Number::toString`（[`js_f64_string`]），两位小数不会漂。
fn client_descriptor(manifest: &meow_plugin::PluginManifest, plugin_dir: &Path) -> Option<Value> {
    let client = manifest.client.as_deref()?;
    // `manifest.client.replace(/^ui\//, "")`：只剥一层前缀
    let entry = client.strip_prefix("ui/").unwrap_or(client);
    let permissions: Vec<Value> = manifest
        .permissions
        .iter()
        .map(|permission| Value::String(permission.as_str().to_owned()))
        .collect();
    let mut out = Map::new();
    out.insert("entry".to_owned(), Value::String(entry.to_owned()));
    out.insert("permissions".to_owned(), Value::Array(permissions));
    // Node 是 `fs.stat(...).catch(() => null)`：目录也算成功，只有 stat 失败才不给 rev
    if let Ok(metadata) = std::fs::metadata(plugin_dir.join("ui").join(entry))
        && let (Some(modified), Some(changed)) = (mtime_ms(&metadata), ctime_ms(&metadata))
    {
        let permissions = manifest
            .permissions
            .iter()
            .map(|permission| permission.as_str())
            .collect::<Vec<_>>()
            .join(",");
        out.insert(
            "rev".to_owned(),
            Value::String(format!(
                "{entry}:{}:{}:{}:{}:{permissions}",
                js_f64_string(modified),
                js_f64_string(changed),
                metadata.len(),
                manifest.version
            )),
        );
    }
    Some(Value::Object(out))
}

/// `fs.stat().ctimeMs`。
///
/// Windows 没有 inode change time：libuv 把 `st_ctim` 填成 `ftLastWriteTime`（实测
/// `ctimeMs === mtimeMs`，同一次写盘后两者完全相同），所以这里与 mtime 同源。
/// Unix 用 `st_ctim`（`MetadataExt::ctime` / `ctime_nsec`），Node 的 libuv 也是它。
fn ctime_ms(metadata: &std::fs::Metadata) -> Option<f64> {
    #[cfg(windows)]
    {
        mtime_ms(metadata)
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some(metadata.ctime() as f64 * 1e3 + metadata.ctime_nsec() as f64 / 1e6)
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = metadata;
        None
    }
}

// ---------------------------------------------------------------------------
// MCP 状态（两条路由共用）
// ---------------------------------------------------------------------------

/// `McpManager.statuses()` 的**磁盘可确定**子集：`{ [name]: state }` + `mcpErrors`。
///
/// 连接状态在 Node 进程内存里（`ready` / `failed` / `needs_auth` 取决于子进程与远端），
/// Rust 侧没有等价状态，不写。唯一能从磁盘 + 进程环境确定的是 `unconfigured`：
/// `McpManager.connectServer` 在 `unresolvedEnvVars(config)` 非空时**不发起连接**，直接落
/// `{ status: "unconfigured", toolCount: 0, missingEnv }`——这段不依赖连接结果，所以照做。
/// 其余 server 不出现（UI 的 `McpStatusBadge` 对 `undefined` 渲染成空），不假装 `connecting`。
///
/// `enabled === false` 的 server 在 `McpManager.start` 里就被跳过（不产生状态），这里同样过滤。
/// 键序 = `readMcpConfig` 的合并顺序（user 在前、project 覆盖原位置），再按普通对象的
/// 枚举顺序重排整数样的键（见 [`js_object_order`]）。
fn mcp_statuses(workspace: &Path, home_dir: &Path) -> (Value, Value) {
    let workspace_text = workspace.to_string_lossy();
    let home_text = home_dir.to_string_lossy();
    let read = read_mcp_config(&workspace_text, &home_text);
    let lookup = |name: &str| std::env::var(name).ok();
    let mut entries: Vec<(String, Value)> = Vec::new();
    for (name, config) in &read.servers {
        if config.enabled_is_false() {
            continue;
        }
        let missing = unresolved_env_vars(config, &lookup);
        if missing.is_empty() {
            // 连接状态未知：`statuses` 是内存态，宁可不出这个键
            continue;
        }
        let state = McpServerState {
            status: ServerStatus::Unconfigured,
            tool_count: 0,
            error: None,
            missing_env: Some(missing),
        };
        entries.push((name.clone(), state.to_value()));
    }
    let statuses = js_object_order(entries);
    let errors = read
        .errors
        .iter()
        .map(|error| Value::String(error.clone()))
        .collect();
    (Value::Object(statuses), Value::Array(errors))
}

// ---------------------------------------------------------------------------
// GET /marketplace/mine
// ---------------------------------------------------------------------------

/// `GET /marketplace/mine` → `{ skills, plugins, mcp }`。
pub async fn marketplace_mine(State(state): State<AppState>) -> Response {
    if let Some(response) =
        crate::routes::peer_passthrough_async("GET", "/marketplace/mine", None).await
    {
        return response;
    }
    let workspace = state.inner.workspace.clone();
    let home_dir = state.inner.home_dir.clone();
    let built =
        tokio::task::spawn_blocking(move || build_marketplace_mine(&workspace, &home_dir)).await;
    match built {
        Ok(Ok(body)) => json_response(StatusCode::OK, &body),
        // Node 的 `mineList` 抛错（manual 标记 / mcp.json 坏 JSON）落在路由链最外层的
        // catch-all：400 `invalid_request` + `error.message`
        Ok(Err(message)) => invalid_request(message),
        Err(error) => invalid_request(error),
    }
}

fn build_marketplace_mine(workspace: &Path, home_dir: &Path) -> Result<Value, String> {
    let ctx = Context::new(home_dir);
    let root = ctx.meow_root();

    // `if (!mineBackfillDone) { ... await backfillSkillMarkers(homeDir).catch(() => undefined); }`
    ensure_skill_markers_once(home_dir);

    let mut markers = list_manual_markers(&root)?;
    // `sort((a, b) => b.addedAt.localeCompare(a.addedAt))`：V8 的 sort 稳定，
    // 同一 addedAt 保留 readdir 顺序；`sort_by` 也是稳定的。
    markers
        .sort_by(|left, right| meow_plugin::sort::compare_locale(&right.added_at, &left.added_at));

    // `discoverSkills([{ dir: <home>/.meowcode/skills, source: "user" }], { allowMissingDescription: true })`
    // 之后按目录名建 Map（id 是目录名，不是 frontmatter 的 name）。
    let skills = discover_skills(
        &[SkillRoot::new(root.join("skills"), SkillSource::User)],
        &DiscoverOptions {
            allow_missing_description: true,
            exclude: None,
        },
    );
    let mut skill_by_id: HashMap<String, usize> = HashMap::new();
    for (index, skill) in skills.iter().enumerate() {
        skill_by_id.entry(skill.id()).or_insert(index);
    }

    let loaded = load_plugins(workspace, home_dir);
    let mut descriptors: HashMap<String, Value> = HashMap::new();
    // `new Map(descriptors().map((d) => [d.id, d]))`：后写覆盖前写——被遮蔽项排在前面，
    // 所以真正的那个插件赢。
    for descriptor in &loaded.descriptors {
        descriptors.insert(descriptor.id().to_owned(), descriptor_json(descriptor));
    }

    let (mcp_values, _) = mcp_statuses(workspace, home_dir);
    let mcp_statuses = mcp_values.as_object();

    // `readUserMcp`（只读 user 根，不合并 project）；坏 JSON 抛错 → 400
    let user_mcp =
        read_user_mcp(&ctx).map_err(|error: MarketplaceError| error.message().to_owned())?;
    let servers = match user_mcp.get("mcpServers") {
        // `mcpConfig.mcpServers ?? {}`：只有 null / undefined 才回落
        Some(Value::Null) | None => Value::Object(Map::new()),
        Some(value) => value.clone(),
    };

    let mut skills_out = Vec::new();
    let mut plugins_out = Vec::new();
    let mut mcp_out = Vec::new();
    for marker in &markers {
        match marker.kind {
            MarketItemType::Skill => {
                let skill = skill_by_id.get(&marker.id).map(|index| &skills[*index]);
                let mut entry = Map::new();
                entry.insert("type".to_owned(), Value::String("skill".to_owned()));
                entry.insert("id".to_owned(), Value::String(marker.id.clone()));
                entry.insert("addedAt".to_owned(), Value::String(marker.added_at.clone()));
                match skill {
                    Some(skill) => {
                        entry.insert("status".to_owned(), Value::String("ok".to_owned()));
                        entry.insert("name".to_owned(), Value::String(skill.name.clone()));
                        entry.insert(
                            "description".to_owned(),
                            Value::String(skill.description.clone()),
                        );
                    }
                    None => {
                        entry.insert("status".to_owned(), Value::String("missing".to_owned()));
                        entry.insert("name".to_owned(), Value::String(marker.id.clone()));
                        entry.insert("description".to_owned(), Value::String(String::new()));
                    }
                }
                skills_out.push(Value::Object(entry));
            }
            MarketItemType::Plugin => {
                let exists = manual_plugin_exists(&root, marker);
                let mut entry = Map::new();
                entry.insert("type".to_owned(), Value::String("plugin".to_owned()));
                entry.insert("id".to_owned(), Value::String(marker.id.clone()));
                entry.insert("addedAt".to_owned(), Value::String(marker.added_at.clone()));
                entry.insert(
                    "status".to_owned(),
                    Value::String(if exists { "ok" } else { "missing" }.to_owned()),
                );
                let descriptor = descriptors.get(&marker.id);
                if let Some(display_name) = descriptor.and_then(|d| d.get("displayName")) {
                    entry.insert("displayName".to_owned(), display_name.clone());
                }
                if let Some(description) = descriptor.and_then(|d| d.get("description")) {
                    entry.insert("description".to_owned(), description.clone());
                }
                entry.insert(
                    "enabled".to_owned(),
                    Value::Bool(
                        descriptor
                            .and_then(|d| d.get("enabled"))
                            .and_then(Value::as_bool)
                            .unwrap_or(false),
                    ),
                );
                if let Some(error) = descriptor.and_then(|d| d.get("error")) {
                    entry.insert("error".to_owned(), error.clone());
                }
                plugins_out.push(Value::Object(entry));
            }
            MarketItemType::Mcp => {
                let server = js_property_lookup(&servers, &marker.id);
                let present = server.as_ref().is_some_and(js_truthy);
                let mut entry = Map::new();
                entry.insert("type".to_owned(), Value::String("mcp".to_owned()));
                entry.insert("id".to_owned(), Value::String(marker.id.clone()));
                entry.insert("addedAt".to_owned(), Value::String(marker.added_at.clone()));
                entry.insert(
                    "status".to_owned(),
                    Value::String(if present { "ok" } else { "missing" }.to_owned()),
                );
                entry.insert(
                    "enabled".to_owned(),
                    Value::Bool(present && !enabled_is_false(server.as_ref())),
                );
                if present && oauth_capable(server.as_ref()) {
                    entry.insert("oauthCapable".to_owned(), Value::Bool(true));
                }
                if let Some(status) = mcp_statuses.and_then(|statuses| statuses.get(&marker.id)) {
                    for key in ["status", "toolCount", "error", "missingEnv"] {
                        let target = if key == "status" { "mcpStatus" } else { key };
                        if let Some(value) = status.get(key) {
                            entry.insert(target.to_owned(), value.clone());
                        }
                    }
                }
                mcp_out.push(Value::Object(entry));
            }
        }
    }

    let mut body = Map::new();
    body.insert("skills".to_owned(), Value::Array(skills_out));
    body.insert("plugins".to_owned(), Value::Array(plugins_out));
    body.insert("mcp".to_owned(), Value::Array(mcp_out));
    Ok(Value::Object(body))
}

/// manual 标记的一条（↔ `listManualMarkers` 的元素）。
struct ManualMarker {
    id: String,
    kind: MarketItemType,
    added_at: String,
    target: String,
}

/// 扫 `<home>/.meowcode/.marketplace/manual-<type>-<id>.json`。
///
/// 不做机器级任何判断：文件名里的 id 必须过 `ID_PATTERN` 且不含 `..`；标记本身必须是
/// `addedAt` / `target` 都是字符串的对象。坏 JSON 与 Node 一样**抛**（→ 400），
/// 而不是静默跳过。
fn list_manual_markers(root: &Path) -> Result<Vec<ManualMarker>, String> {
    let marker_dir = root.join(".marketplace");
    let Ok(entries) = std::fs::read_dir(&marker_dir) else {
        return Ok(Vec::new());
    };
    let mut markers = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some((kind, id)) = parse_manual_marker_name(&name) else {
            continue;
        };
        if !is_safe_id(&id) {
            continue;
        }
        // `readJsonFile`：ENOENT 之外（含解析失败）都抛
        let Some(marker) = read_json_file(&marker_dir.join(&name))? else {
            continue;
        };
        // `typeof marker.addedAt !== "string" || typeof marker.target !== "string"` 跳过；
        // 非对象（falsy / 标量）同样跳过。
        let (Some(added_at), Some(target)) = (
            marker.get("addedAt").and_then(Value::as_str),
            marker.get("target").and_then(Value::as_str),
        ) else {
            continue;
        };
        markers.push(ManualMarker {
            id,
            kind,
            added_at: added_at.to_owned(),
            target: target.to_owned(),
        });
    }
    Ok(markers)
}

/// `/^manual-(skill|plugin|mcp)-(.+)\.json$/`。
fn parse_manual_marker_name(name: &str) -> Option<(MarketItemType, String)> {
    let rest = name.strip_prefix("manual-")?.strip_suffix(".json")?;
    for kind in [
        MarketItemType::Skill,
        MarketItemType::Plugin,
        MarketItemType::Mcp,
    ] {
        if let Some(id) = rest
            .strip_prefix(kind.as_str())
            .and_then(|rest| rest.strip_prefix('-'))
        {
            if id.is_empty() {
                return None;
            }
            return Some((kind, id.to_owned()));
        }
    }
    None
}

/// `manualPluginExists(marker, ctx)`。
///
/// `target` 非空时必须是 meow 根**之内**的路径；Node 用的是字面 `startsWith(root + sep)`，
/// 即使 Windows 也大小写敏感——所以这里同样按字符串前缀比，不用 `paths::is_inside`
/// （后者在 Windows 下会忽略大小写，`.toUpperCase()` 的绝对路径会从 missing 变 ok）。
fn manual_plugin_exists(root: &Path, marker: &ManualMarker) -> bool {
    if !marker.target.is_empty() {
        let resolved = resolve_from(root, &marker.target);
        let root_text = root.to_string_lossy();
        let prefix = format!("{root_text}{}", std::path::MAIN_SEPARATOR);
        return resolved.as_path() != root
            && resolved.to_string_lossy().starts_with(&prefix)
            && resolved.exists();
    }
    let plugins = root.join("plugins");
    plugins.join(format!("{}.ts", marker.id)).exists() || plugins.join(&marker.id).exists()
}

/// `JSON.stringify` 的键序：整数样的键（规范十进制、`0 <= n < 2^32-1`）按数值升序排在最前，
/// 其余键按插入序。Node 的 `mcp.statuses()` 返回普通对象（不是 Map），`JSON.stringify` 按
/// `Object.keys` 的枚举顺序写出，数值键会被提到最前。
fn js_object_order(entries: Vec<(String, Value)>) -> Map<String, Value> {
    let mut indexed: Vec<(usize, String, Value)> = Vec::new();
    let mut rest: Vec<(String, Value)> = Vec::new();
    for (key, value) in entries {
        match canonical_array_index(&key) {
            Some(index) => indexed.push((index, key, value)),
            None => rest.push((key, value)),
        }
    }
    indexed.sort_by_key(|(index, _, _)| *index);
    let mut out = Map::new();
    for (_, key, value) in indexed {
        out.insert(key, value);
    }
    for (key, value) in rest {
        out.insert(key, value);
    }
    out
}

/// JS 的 `record[key]`：对象按键取、数组按规范十进制下标取、字符串按 UTF-16 码元取
/// （`mcpServers` 写成数组时 Node 的 `servers[marker.id]` 就是这样取到元素的）。
fn js_property_lookup(value: &Value, key: &str) -> Option<Value> {
    match value {
        Value::Object(map) => map.get(key).cloned(),
        Value::Array(items) => items.get(canonical_array_index(key)?).cloned(),
        Value::String(text) => {
            let index = canonical_array_index(key)?;
            text.encode_utf16()
                .nth(index)
                .map(|unit| Value::String(String::from_utf16_lossy(&[unit])))
        }
        _ => None,
    }
}

/// JS 数组的「规范数字字符串」下标：`"0"` 或非零开头的十进制，且小于 `2^32 - 1`。
fn canonical_array_index(key: &str) -> Option<usize> {
    if key.is_empty() || (key.len() > 1 && key.starts_with('0')) {
        return None;
    }
    if !key.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let index: u64 = key.parse().ok()?;
    (index < 4_294_967_295).then_some(index as usize)
}

/// `server.enabled !== false`（`server` 是非对象时属性是 `undefined`，也算 true）。
fn enabled_is_false(server: Option<&Value>) -> bool {
    matches!(
        server.and_then(|server| server.get("enabled")),
        Some(Value::Bool(false))
    )
}

/// `typeof server?.url === "string" && server.url.length > 0`。
fn oauth_capable(server: Option<&Value>) -> bool {
    server
        .and_then(|server| server.get("url"))
        .and_then(Value::as_str)
        .is_some_and(|url| !url.is_empty())
}

// ---------------------------------------------------------------------------
// 「我的」历史技能补标记（↔ `backfillSkillMarkers`）
// ---------------------------------------------------------------------------

/// 一次性补标记。Node 用进程级 `mineBackfillDone` 布尔；一个 server 实例只服务一个 home，
/// 所以按 home 去重与之一致（同一进程换 home 只出现在测试里）。
fn ensure_skill_markers_once(home_dir: &Path) {
    static BACKFILLED: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();
    let backfilled = BACKFILLED.get_or_init(|| Mutex::new(HashSet::new()));
    {
        let mut guard = backfilled
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !guard.insert(home_dir.to_path_buf()) {
            return;
        }
    }
    backfill_skill_markers(home_dir);
}

/// 给 `<home>/.meowcode/skills/<id>/SKILL.md` 但没有 manual 标记的技能补一条；
/// 已有市场安装标记（`skill-<id>.json`）的跳过。单个失败不影响其它技能。
fn backfill_skill_markers(home_dir: &Path) {
    let root = home_dir.join(".meowcode");
    let skills_dir = root.join("skills");
    let marker_dir = root.join(".marketplace");
    let Ok(entries) = std::fs::read_dir(&skills_dir) else {
        return;
    };
    for entry in entries.flatten() {
        // `Dirent.isDirectory()` 不跟随符号链接
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_dir() {
            continue;
        }
        let id = entry.file_name().to_string_lossy().into_owned();
        if !is_safe_id(&id) {
            continue;
        }
        if !skills_dir.join(&id).join("SKILL.md").exists() {
            continue;
        }
        if marker_dir.join(format!("manual-skill-{id}.json")).exists() {
            continue;
        }
        if marker_dir.join(format!("skill-{id}.json")).exists() {
            continue;
        }
        let _ = write_manual_marker(home_dir, "skill", &id, &format!("skills/{id}"));
    }
}

/// `writeManualMarkerFile`：紧凑 JSON、键序 `id → type → target → addedAt`、父目录自动创建。
fn write_manual_marker(home_dir: &Path, kind: &str, id: &str, target: &str) -> std::io::Result<()> {
    let file = home_dir
        .join(".meowcode")
        .join(".marketplace")
        .join(format!("manual-{kind}-{id}.json"));
    let mut marker = Map::new();
    marker.insert("id".to_owned(), Value::String(id.to_owned()));
    marker.insert("type".to_owned(), Value::String(kind.to_owned()));
    marker.insert("target".to_owned(), Value::String(target.to_owned()));
    marker.insert("addedAt".to_owned(), Value::String(iso_now()));
    write_json_atomic(&file, &Value::Object(marker))
}

fn invalid_request(message: impl std::fmt::Display) -> Response {
    json_response(
        StatusCode::BAD_REQUEST,
        &ErrorBody::new("invalid_request", message.to_string()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn temp_root(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "meow-plugin-registry-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("临时目录必须可创建");
        root
    }

    fn put(root: &Path, relative: &str, text: &str) -> PathBuf {
        let file = relative
            .split('/')
            .filter(|part| !part.is_empty())
            .fold(root.to_path_buf(), |base, part| base.join(part));
        if let Some(parent) = file.parent() {
            std::fs::create_dir_all(parent).expect("父目录必须可创建");
        }
        std::fs::write(&file, text).expect("fixture 文件必须可写");
        file
    }

    #[test]
    fn panel_title_is_the_entry_directory_name() {
        let root = temp_root("panel");
        // 单文件插件的入口在 plugins 根：`path.basename(path.dirname(entry))` 就是 "plugins"
        let plugins = root.join("plugins");
        put(&plugins, "ui/index.html", "<html></html>\n");
        let panel = panel_descriptor(&plugins).expect("ui/index.html 是文件 → 有面板");
        assert_eq!(
            serde_json::to_string(&panel).unwrap(),
            r#"{"title":"plugins","entry":"index.html"}"#
        );
        // `!stats.isFile()`：同名目录不算面板
        let directory = root.join("directory");
        std::fs::create_dir_all(directory.join("ui/index.html")).unwrap();
        assert!(panel_descriptor(&directory).is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn marker_names_follow_the_node_regex() {
        assert_eq!(
            parse_manual_marker_name("manual-skill-alpha.json"),
            Some((MarketItemType::Skill, "alpha".to_owned()))
        );
        assert_eq!(
            parse_manual_marker_name("manual-mcp-git-hub.json"),
            Some((MarketItemType::Mcp, "git-hub".to_owned()))
        );
        // 贪婪 `(.+)`：最后一个 `.json` 才是后缀
        assert_eq!(
            parse_manual_marker_name("manual-plugin-a.json.json"),
            Some((MarketItemType::Plugin, "a.json".to_owned()))
        );
        assert_eq!(parse_manual_marker_name("manual-skill-.json"), None);
        assert_eq!(parse_manual_marker_name("manual-skill.json"), None);
        assert_eq!(parse_manual_marker_name("skill-alpha.json"), None);
    }

    #[test]
    fn array_indices_are_canonical_decimal_strings() {
        assert_eq!(canonical_array_index("0"), Some(0));
        assert_eq!(canonical_array_index("12"), Some(12));
        assert_eq!(canonical_array_index("01"), None);
        assert_eq!(canonical_array_index("-0"), None);
        assert_eq!(canonical_array_index("1.0"), None);
        assert_eq!(canonical_array_index(""), None);
        let servers = json!([{ "url": "https://a" }, { "enabled": false }]);
        assert_eq!(
            js_property_lookup(&servers, "0").and_then(|v| v.get("url").cloned()),
            Some(json!("https://a"))
        );
        // 字符串下标按 UTF-16 码元取（`"abc"[1] === "b"`）
        assert_eq!(js_property_lookup(&json!("abc"), "1"), Some(json!("b")));
        assert_eq!(js_property_lookup(&json!(7), "0"), None);
    }

    #[test]
    fn integer_like_keys_come_first_in_js_objects() {
        let ordered = js_object_order(vec![
            ("10".to_owned(), json!(1)),
            ("b".to_owned(), json!(2)),
            ("2".to_owned(), json!(3)),
            ("4294967295".to_owned(), json!(4)),
            ("01".to_owned(), json!(5)),
        ]);
        let keys: Vec<String> = ordered.keys().cloned().collect();
        // 数组下标样的键升序在前；`2^32-1` 与 `01` 不是下标，保持插入序
        assert_eq!(
            keys,
            vec![
                "2".to_owned(),
                "10".to_owned(),
                "b".to_owned(),
                "4294967295".to_owned(),
                "01".to_owned(),
            ]
        );
    }

    #[test]
    fn manual_targets_must_stay_inside_the_meow_root_with_literal_prefix_matching() {
        let root = temp_root("manual-target");
        let meow_root = root.join("meow");
        std::fs::create_dir_all(meow_root.join("plugins")).unwrap();
        put(&meow_root, "plugins/inside.ts", "x");
        put(&root, "outside.ts", "x");

        let inside = ManualMarker {
            id: "inside".to_owned(),
            kind: MarketItemType::Plugin,
            added_at: String::new(),
            target: "plugins/inside.ts".to_owned(),
        };
        assert!(manual_plugin_exists(&meow_root, &inside));

        let outside = ManualMarker {
            target: "../outside.ts".to_owned(),
            ..inside
        };
        assert!(!manual_plugin_exists(&meow_root, &outside));

        // 空 target 回退 `<id>.ts`
        let fallback = ManualMarker {
            id: "inside".to_owned(),
            target: String::new(),
            ..outside
        };
        assert!(manual_plugin_exists(&meow_root, &fallback));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn backfill_skips_marked_and_invalid_skill_directories() {
        let root = temp_root("backfill");
        let home = root.join("home");
        put(&home, ".meowcode/skills/fresh/SKILL.md", "body\n");
        put(&home, ".meowcode/skills/taken/SKILL.md", "body\n");
        put(&home, ".meowcode/skills/market/SKILL.md", "body\n");
        put(&home, ".meowcode/skills/not-a-skill/README.md", "x\n");
        put(&home, ".meowcode/skills/BAD..id/SKILL.md", "x\n");
        put(
            &home,
            ".meowcode/.marketplace/manual-skill-taken.json",
            r#"{"id":"taken","type":"skill","target":"skills/taken","addedAt":"2024-01-01T00:00:00.000Z"}"#,
        );
        put(
            &home,
            ".meowcode/.marketplace/skill-market.json",
            r#"{"id":"market","type":"skill","source":"x","installedAt":"2024-01-01T00:00:00.000Z"}"#,
        );

        backfill_skill_markers(&home);

        let marker_dir = home.join(".meowcode").join(".marketplace");
        let fresh = std::fs::read_to_string(marker_dir.join("manual-skill-fresh.json")).unwrap();
        // 键序与紧凑格式都是 Node `writeJsonAtomic` 的字节
        assert!(
            fresh
                .starts_with(r#"{"id":"fresh","type":"skill","target":"skills/fresh","addedAt":""#)
        );
        assert!(fresh.ends_with("\"}"));
        assert!(!marker_dir.join("manual-skill-not-a-skill.json").exists());
        assert!(!marker_dir.join("manual-skill-BAD..id.json").exists());
        assert!(!marker_dir.join("manual-skill-market.json").exists());

        let _ = std::fs::remove_dir_all(&root);
    }
}
