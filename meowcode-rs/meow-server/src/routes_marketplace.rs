//! 官方市场与社区来源的读路由：`GET /marketplace`、`GET /marketplace/detail`、
//! `GET /marketplace/community`、`GET /marketplace/community/detail`。
//!
//! 对齐 `src/server/server.ts` 的四个分支（`:4190` / `:4197` / `:4298` / `:4317`）。
//! 安装 / 卸载 / 手动导入要动插件系统（`reloadAfterMarketChange`），留给 P3。
//!
//! 挂进 `lib.rs::build` 的 `.route(...)` 由主会话统一做，这里只提供 `State<AppState>` 形态的
//! 处理器。
//!
//! 三处路由层的语义最容易漂移，都在这里钉住：
//! - `/marketplace/detail` 的**两级兜底**：市场 `not_found` 时，skill 先读本地
//!   `~/.meowcode/skills/<id>/SKILL.md`，再退到内置插件 manifest（内置兜底不看 type）；
//! - `/marketplace/community` 用官方 `ids()` 去重，且**整个分支**（含 `ids()`）失败都回
//!   502 `community_source_failed`；
//! - 官方 `/marketplace` 没有自己的 try/catch：抛出的任何错误都由路由链最外层的 catch-all
//!   回 400 `invalid_request` + 错误文本。

use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, RwLock};

use axum::extract::{RawQuery, State};
use axum::http::StatusCode;
use axum::response::Response;
use meow_marketplace::community::{CommunitySource, ListOptions};
use meow_marketplace::marketplace::{
    Context, Detail, Error, MarketItemType, MarketplaceStore, is_safe_id,
    parse_markdown_frontmatter, read_json_file, utf16_prefix,
};
use meow_protocol::ErrorBody;
use meow_store::icon;
use meow_store::js::trim_js;
use serde::Serialize;
use serde_json::{Map, Value};

use crate::{AppState, json_response};

const INVALID_DETAIL_QUERY: &str = "id and type (skill|plugin|mcp) are required";

// ---------------------------------------------------------------------------
// 响应形状
// ---------------------------------------------------------------------------

/// `{ items, icons }`——键序是契约：契约测试比的是序列化后的字符串。
#[derive(Serialize)]
struct ListResponse {
    items: Vec<Value>,
    icons: Map<String, Value>,
}

// ---------------------------------------------------------------------------
// GET /marketplace
// ---------------------------------------------------------------------------

/// `GET /marketplace` → `{ items, icons }`（bundles 索引 + 每项 installed/envReady/oauthCapable）。
pub async fn marketplace_list(State(state): State<AppState>) -> Response {
    let home_dir = state.inner.home_dir.clone();
    let listing = tokio::task::spawn_blocking(move || {
        MarketplaceStore::new(bundles_dir_from_env()).list(&Context::new(home_dir))
    })
    .await;
    match listing {
        Ok(Ok(listing)) => json_response(
            StatusCode::OK,
            &ListResponse {
                items: listing.entries,
                icons: listing.icons,
            },
        ),
        // 这条分支没有自己的 try/catch：抛出的任何错误都落到路由链最外层的 catch-all
        Ok(Err(error)) => invalid_request(error.message()),
        Err(error) => invalid_request(error),
    }
}

// ---------------------------------------------------------------------------
// GET /marketplace/detail
// ---------------------------------------------------------------------------

/// `GET /marketplace/detail?id=&type=` → `{ item, detail? }`。
///
/// 两级兜底：市场 `not_found` 时，skill 先读本地 SKILL.md（「我的」点开详情），再退到内置插件
/// manifest（桌面端点「已加载插件」里的内置行）。本地那级只对 `type=skill` 生效。
pub async fn marketplace_detail(
    State(state): State<AppState>,
    RawQuery(query): RawQuery,
) -> Response {
    let query = query.as_deref();
    let id = trim_js(&query_param(query, "id").unwrap_or_default()).to_owned();
    let Some(item_type) = query_param(query, "type")
        .as_deref()
        .and_then(MarketItemType::parse)
    else {
        return invalid_request(INVALID_DETAIL_QUERY);
    };
    if id.is_empty() {
        return invalid_request(INVALID_DETAIL_QUERY);
    }

    let home_dir = state.inner.home_dir.clone();
    let for_task = id.clone();
    let detail = tokio::task::spawn_blocking(move || {
        let store = MarketplaceStore::new(bundles_dir_from_env());
        let ctx = Context::new(home_dir.clone());
        match store.detail(&for_task, item_type, &ctx) {
            Ok(detail) => Ok(detail),
            Err(error) => {
                if error.is_not_found() {
                    if item_type == MarketItemType::Skill
                        && let Some(local) = read_local_skill_detail(&home_dir, &for_task)
                    {
                        return Ok(local);
                    }
                    if let Some(fallback) = builtin_detail_fallback(&for_task) {
                        return Ok(fallback);
                    }
                }
                Err(error)
            }
        }
    })
    .await;

    match detail {
        Ok(Ok(detail)) => json_response(StatusCode::OK, &detail),
        Ok(Err(error)) => send_marketplace_error(&error),
        Err(error) => invalid_request(error),
    }
}

/// `readLocalSkillDetail`：市场索引没有该 id 时读 `~/.meowcode/skills/<id>/SKILL.md`。
///
/// `detail` 是 `body.slice(0, 60_000)`——**没有**省略号（官方 `detail()` 的 60k 截断带 `…`）。
fn read_local_skill_detail(home_dir: &Path, id: &str) -> Option<Detail> {
    if !is_safe_id(id) {
        return None;
    }
    let path = home_dir
        .join(".meowcode")
        .join("skills")
        .join(id)
        .join("SKILL.md");
    let bytes = std::fs::read(&path).ok()?;
    let (meta, body) = parse_markdown_frontmatter(&String::from_utf8_lossy(&bytes));
    let name = meta
        .get("name")
        .filter(|value| !value.is_empty())
        .cloned()
        .unwrap_or_else(|| id.to_owned());
    let description = meta.get("description").cloned().unwrap_or_default();

    let mut item = Map::new();
    item.insert("id".to_owned(), Value::String(id.to_owned()));
    item.insert("type".to_owned(), Value::String("skill".to_owned()));
    item.insert("name".to_owned(), Value::String(name));
    item.insert("description".to_owned(), Value::String(description));
    item.insert("category".to_owned(), Value::String(String::new()));
    item.insert("source".to_owned(), Value::String("local".to_owned()));
    item.insert("tags".to_owned(), Value::Array(Vec::new()));
    item.insert("version".to_owned(), Value::String(String::new()));
    item.insert("entry".to_owned(), Value::String(format!("skills/{id}")));
    item.insert("entryKind".to_owned(), Value::String("dir".to_owned()));
    Some(Detail {
        item: Value::Object(item),
        detail: Some(utf16_prefix(&body, 60_000)),
    })
}

/// `builtinDetailFallback`：内置插件不在市场索引里，用随包内置的 manifest 合成条目。
///
/// 注意合成的条目**没有** `entry` / `entryKind`（↔ `src/plugins/builtin-meta.ts`）。
fn builtin_detail_fallback(id: &str) -> Option<Detail> {
    let meta = BUILTIN_PLUGIN_META
        .iter()
        .find(|(plugin_id, _)| *plugin_id == id)
        .map(|(_, meta)| meta)?;
    let mut item = Map::new();
    item.insert("id".to_owned(), Value::String(id.to_owned()));
    item.insert("type".to_owned(), Value::String("plugin".to_owned()));
    item.insert(
        "name".to_owned(),
        Value::String(meta.display_name.to_owned()),
    );
    item.insert(
        "description".to_owned(),
        Value::String(meta.description.to_owned()),
    );
    item.insert("category".to_owned(), Value::String("内置".to_owned()));
    item.insert("source".to_owned(), Value::String("builtin".to_owned()));
    item.insert(
        "tags".to_owned(),
        Value::Array(
            meta.tags
                .iter()
                .map(|tag| Value::String((*tag).to_owned()))
                .collect(),
        ),
    );
    item.insert("version".to_owned(), Value::String("1.0".to_owned()));
    Some(Detail {
        item: Value::Object(item),
        detail: Some(meta.detail.to_owned()),
    })
}

/// `BUILTIN_PLUGIN_META`（`src/plugins/builtin-meta.ts`）里 `/marketplace/detail` 兜底用到的四个字段。
struct BuiltinMeta {
    display_name: &'static str,
    description: &'static str,
    tags: &'static [&'static str],
    detail: &'static str,
}

/// 逐字取自 `src/plugins/builtin-meta.ts`（`iconSvg` 不参与兜底，没有搬）。
static BUILTIN_PLUGIN_META: &[(&str, BuiltinMeta)] = &[
    (
        "claude-code-hooks",
        BuiltinMeta {
            display_name: "Claude Code hooks 桥接",
            description: "读取 ~/.claude 与工作区 .claude 下的 settings.json，把 Claude Code 生态的 hook 脚本桥接进 MeowCode：PreToolUse / PostToolUse / UserPromptSubmit / Stop / SessionStart 五个事件，退出码与 JSON stdout 语义与 Claude Code 一致。脚本即配即用，不需要时在插件页停用。",
            tags: &["claude-code", "hooks"],
            detail: r#"把 **Claude Code 生态的 hooks 脚本**桥接进 MeowCode：读取 Claude Code 的 settings.json，按相同的事件语义与退出码约定执行你现成的 hook 脚本，无需改写。

## 读取的配置

按以下顺序拼接（全部执行，本地优先）：

1. `~/.claude/settings.json`（全局）
2. `<工作区>/.claude/settings.json`（项目）
3. `<工作区>/.claude/settings.local.json`（项目本地）

## 事件映射

| Claude Code 事件 | MeowCode hook | 行为 |
| --- | --- | --- |
| `PreToolUse` | `tool_call` | 退出码 2 阻止工具执行（stderr 作为原因返回给模型）；stdout JSON `permissionDecision: deny` 同样阻止；`matcher` 正则匹配工具名 |
| `PostToolUse` | `tool_result` | block 决策退化为在工具输出后附注原因（工具已执行，无法撤销） |
| `UserPromptSubmit` | `prompt_submit` | block 拦截提交；`additionalContext` 追加进提交文本 |
| `Stop` | `turn_stop` | `decision: block` / `continue: false` 拦截回合收尾并续跑（如强制跑测试）；`stop_hook_active` 透传 |
| `SessionStart` | `session_start` | 仅观察 |

## 执行模型

每个 command 经 shell 子进程运行（macOS / Linux 走 `sh`，Windows 走 `cmd`），hook 上下文以 Claude Code 的 JSON 格式写入 stdin；每条 command 可单独配置 `timeout`（秒，默认 60），超时按非阻断错误放行。

## 信任模型

CC hooks 是**你自己配置的任意代码**，信任级别与 `run_command` 的 full 模式相同。不需要时在插件页停用本插件（只写禁用列表，不删任何文件）；Windows 上 `.sh` 脚本需写成 `bash script.sh`。
"#,
        },
    ),
    (
        "computer-control",
        BuiltinMeta {
            display_name: "电脑控制",
            description: "让 agent 看到并操作这台电脑：截屏、鼠标点击、键盘输入、滚动、拖拽、窗口切换、剪贴板读写（10 个 computer_* 工具）。坐标以最近一次截图的像素空间为准并自动换算 DPI。启用插件即授权 agent 控机，时间线里每个动作可见可中止。",
            tags: &["computer", "windows", "automation"],
            detail: r#"让 agent 看到、点到、打出你的电脑：截屏、鼠标点击、键盘输入、滚动、拖拽、窗口切换、剪贴板读写，共 10 个 `computer_*` 工具。实现参考 UI-TARS-desktop（Electron desktopCapturer 截图 + SendInput 注入）与 Anthropic computer-use 的动作空间。

## 工作方式

1. 先 `computer_screenshot` 截屏（自动缩放到 ≤1280 宽并随结果返回图片）；
2. 用 `computer_click` / `computer_scroll` / `computer_drag` 操作——坐标以**最近一次截图的像素空间**为准，插件自动换算成屏幕物理坐标（含 DPI 缩放）；
3. `computer_type` 打字走「剪贴板 + CtrlV」（Unicode/IME 可靠，会临时占用并恢复剪贴板）；
4. 每个动作后再截屏确认结果，逐步推进。

## 窗口与剪贴板

`computer_window_list` 列出可见窗口（标题/hwnd/进程名），`computer_window_activate` 把窗口切到前台；`computer_clipboard` 读写文本剪贴板。

## 已知边界

- 仅支持 Windows；需要桌面会话（锁屏 / 远程会话断开时截图为黑屏或失败）
- 以管理员身份运行的窗口收不到普通权限的注入输入（UIPI 系统限制）
- 个别应用（全屏独占 / 反作弊 / 部分游戏）对合成输入不敏感
- 打字用剪贴板粘贴实现，剪贴板文本会被临时替换（尽力恢复）

## 授权模型

**在插件页启用本插件 = 授权 agent 控制这台电脑**，工具调用不再逐次弹审批；会话时间线里每个动作可见、可中止。不需要时在插件页停用即可。
"#,
        },
    ),
    (
        "extension-authoring",
        BuiltinMeta {
            display_name: "技能与插件创作",
            description: "让 AI 直接帮你新建技能或插件：技能写入 ~/.meowcode/skills 并即刻可用，插件写入 ~/.meowcode/plugins 后热重载加载。插件是任意代码，创建前会弹审批。",
            tags: &["skill", "plugin", "authoring"],
            detail: r#"让 agent 直接帮你**新建技能或插件**，创建完就是已安装、可用的状态。

## 它能做什么

- **创建技能**（`create_skill`）：把一套流程或知识写成 `SKILL.md`，安装到 `~/.meowcode/skills/<id>/`。创建后出现在输入框 `/` 面板与「我的」，下一轮对话起进入技能索引。
- **创建插件**（`create_plugin`）：生成单文件插件，安装到 `~/.meowcode/plugins/<id>.ts`，写入后热重载插件系统，新工具下一轮即可调用。可在「已加载插件」与「我的」看到。

## 安全边界

- 插件是**任意代码**：`create_plugin` 每次调用都会弹审批，确认后才落盘并加载；不需要时在插件页停用或卸载。
- 只覆盖本功能创建的产物：已有同名技能/插件若不是 AI 创建的、或来自市场/内置，一律拒绝覆盖。
- 技能创建会让上下文里的技能索引变化一次（下一轮生效）。
- 当前只支持单文件插件；需要 UI 面板或多文件目录的插件请手动放置。

## 使用方式

对话里直接说「帮我做一个技能：……」「帮我加一个统计字数的插件」，模型会确认需求并调用对应工具；内置技能「技能与插件创作」里有完整的调用约定与插件 API 示例。
"#,
        },
    ),
];

/// 启动后台修复：老版本安装的社区插件只有 `<id>.ts`，没有图标 sidecar，导致
/// `/plugins` 描述符缺 `iconUrl`（已安装列表与输入框插件引用都掉成字母兜底）。
///
/// 只在确有缺口时才访问社区源（图标按条目单独拉，不跑整张列表）；写入后发
/// `plugins_changed` 钩子，插件宿主监听文件变化也会兜底重载。
pub async fn repair_installed_plugin_icons(home_dir: PathBuf) {
    let ctx = Context::new(home_dir);
    let root = ctx.meow_root();
    let plugins_dir = root.join("plugins");
    let Ok(entries) = std::fs::read_dir(root.join(".marketplace")) else {
        return;
    };
    let mut missing: Vec<String> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(id) = name
            .strip_prefix("plugin-")
            .and_then(|rest| rest.strip_suffix(".json"))
        else {
            continue;
        };
        if !is_safe_id(id) || icon::plugin_icon_data_url(&plugins_dir, id).is_some() {
            continue;
        }
        let Ok(Some(marker)) = read_json_file(&entry.path()) else {
            continue;
        };
        if marker.get("source").and_then(Value::as_str) != Some("community") {
            continue;
        }
        missing.push(id.to_owned());
    }
    if missing.is_empty() {
        return;
    }
    let source = community_source();
    let mut repaired = false;
    for id in missing {
        match source.plugin_icon(&id, &ctx).await {
            Ok(Some((icon_name, bytes))) => {
                repaired |= icon::write_plugin_icon(&plugins_dir, &id, &icon_name, &bytes);
            }
            Ok(None) => {}
            Err(error) => {
                eprintln!("[meow-agent-server] plugin icon repair failed for {id}: {error}");
            }
        }
    }
    if repaired {
        crate::hooks::notify(crate::hooks::HookKind::PluginsChanged);
    }
}

// ---------------------------------------------------------------------------
// GET /marketplace/community
// ---------------------------------------------------------------------------

/// `GET /marketplace/community?refresh=1` → `{ items, icons }`。
///
/// `?refresh=1` 强制失效缓存；与官方撞 id 的条目被跳过。整条分支（含官方 `ids()`）失败都回
/// 502 `community_source_failed`。
pub async fn marketplace_community(
    State(state): State<AppState>,
    RawQuery(query): RawQuery,
) -> Response {
    let refresh = query_param(query.as_deref(), "refresh").as_deref() == Some("1");
    let official_ids =
        tokio::task::spawn_blocking(|| MarketplaceStore::new(bundles_dir_from_env()).ids()).await;
    let official_ids = match official_ids {
        Ok(ids) => ids.into_iter().collect(),
        Err(error) => return community_source_failed(error.to_string()),
    };

    let ctx = Context::new(state.inner.home_dir.clone());
    let options = ListOptions {
        refresh,
        official_ids: Some(official_ids),
    };
    match community_source().list(&ctx, &options).await {
        Ok(listing) => json_response(
            StatusCode::OK,
            &ListResponse {
                items: listing.entries,
                icons: listing.icons,
            },
        ),
        Err(error) => community_source_failed(error.message().to_owned()),
    }
}

// ---------------------------------------------------------------------------
// GET /marketplace/community/detail
// ---------------------------------------------------------------------------

/// `GET /marketplace/community/detail?id=&type=` → `{ item, detail? }`（技能 → SKILL.md 正文）。
pub async fn marketplace_community_detail(
    State(state): State<AppState>,
    RawQuery(query): RawQuery,
) -> Response {
    let query = query.as_deref();
    let id = trim_js(&query_param(query, "id").unwrap_or_default()).to_owned();
    let Some(item_type) = query_param(query, "type")
        .as_deref()
        .and_then(MarketItemType::parse)
    else {
        return invalid_request(INVALID_DETAIL_QUERY);
    };
    if id.is_empty() {
        return invalid_request(INVALID_DETAIL_QUERY);
    }

    let ctx = Context::new(state.inner.home_dir.clone());
    match community_source().detail(&id, item_type, &ctx).await {
        Ok(detail) => json_response(StatusCode::OK, &detail),
        Err(error) => send_marketplace_error(&error),
    }
}

// ---------------------------------------------------------------------------
// 进程级社区源（↔ Node 的模块级 `communityMarket`）
// ---------------------------------------------------------------------------

static COMMUNITY: OnceLock<RwLock<Option<Arc<CommunitySource>>>> = OnceLock::new();

fn community_cell() -> &'static RwLock<Option<Arc<CommunitySource>>> {
    COMMUNITY.get_or_init(|| RwLock::new(None))
}

/// 懒创建：内存缓存与图标缓存必须跨请求共享，否则「TTL 内不重复拉树」这条语义就没了。
fn community_source() -> Arc<CommunitySource> {
    let cell = community_cell();
    {
        let guard = cell.read().unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(existing) = guard.as_ref() {
            return Arc::clone(existing);
        }
    }
    let mut guard = cell
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(existing) = guard.as_ref() {
        return Arc::clone(existing);
    }
    let created = Arc::new(CommunitySource::new());
    *guard = Some(Arc::clone(&created));
    created
}

/// 换掉（或清空）进程级社区源。契约测试每个用例都要一份全新的内存/图标缓存
/// （Node 侧是每个用例一个全新进程），所以需要这个钩子；生产路径不会调用它。
pub fn install_community_source(source: Option<CommunitySource>) {
    let mut guard = community_cell()
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *guard = source.map(Arc::new);
}

// ---------------------------------------------------------------------------
// 错误映射
// ---------------------------------------------------------------------------

/// Node 路由链最外层的 catch-all：处理分支里抛出的任何错误都回 400 `invalid_request` + 错误文本。
fn invalid_request(message: impl std::fmt::Display) -> Response {
    json_response(
        StatusCode::BAD_REQUEST,
        &ErrorBody::new("invalid_request", message.to_string()),
    )
}

/// `sendMarketplaceError`：not_found→404、not_managed/conflict→409、其余 400；
/// 非 `MarketplaceError` 回 500 `marketplace_failed`。
fn send_marketplace_error(error: &Error) -> Response {
    match error {
        Error::Marketplace(inner) => {
            let status =
                StatusCode::from_u16(inner.code.http_status()).unwrap_or(StatusCode::BAD_REQUEST);
            json_response(
                status,
                &ErrorBody::new(inner.code.as_str(), inner.message.clone()),
            )
        }
        Error::Other(message) => json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            &ErrorBody::new("marketplace_failed", message.clone()),
        ),
    }
}

fn community_source_failed(message: impl Into<String>) -> Response {
    json_response(
        StatusCode::BAD_GATEWAY,
        &ErrorBody::new("community_source_failed", message),
    )
}

/// `MEOWCODE_MARKETPLACE_DIR`；缺省与空串一样按「没有 bundles」处理（Node 的 `!bundlesDir`）。
fn bundles_dir_from_env() -> Option<PathBuf> {
    std::env::var("MEOWCODE_MARKETPLACE_DIR")
        .ok()
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

// ---------------------------------------------------------------------------
// 查询串
// ---------------------------------------------------------------------------

/// `URLSearchParams.get(name)` 的等价物：与 `routes.rs` / `routes_skills.rs` 里的同名函数同口径
/// （`+` 视为空格，百分号解码按 UTF-8，非法转义原样保留，同名多个取第一个）。
fn query_param(query: Option<&str>, name: &str) -> Option<String> {
    let query = query?;
    query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .find_map(|pair| {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            (percent_decode(&key.replace('+', " ")) == name)
                .then(|| percent_decode(&value.replace('+', " ")))
        })
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            if let Ok(byte) = u8::from_str_radix(&input[index + 1..index + 3], 16) {
                out.push(byte);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use meow_marketplace::marketplace::ErrorCode;

    #[test]
    fn query_params_follow_url_search_params() {
        assert_eq!(
            query_param(Some("id=demo&type=skill"), "id").as_deref(),
            Some("demo")
        );
        assert_eq!(
            query_param(Some("id=demo&type=skill"), "type").as_deref(),
            Some("skill")
        );
        // 空格在 query 里是 `+`；同名多个取第一个
        assert_eq!(
            query_param(Some("id=a+b&id=c"), "id").as_deref(),
            Some("a b")
        );
        assert_eq!(query_param(Some("type"), "type").as_deref(), Some(""));
        assert_eq!(query_param(Some("id=x"), "missing"), None);
        assert_eq!(query_param(None, "id"), None);
    }

    #[test]
    fn builtin_fallback_matches_the_manifest_shape() {
        let fallback = builtin_detail_fallback("computer-control").expect("built-in plugin");
        let keys: Vec<&str> = fallback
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
                "version"
            ]
        );
        assert_eq!(fallback.item["category"], "内置");
        assert_eq!(fallback.item["source"], "builtin");
        assert_eq!(fallback.item["version"], "1.0");
        assert!(builtin_detail_fallback("nope").is_none());
    }

    #[test]
    fn error_codes_map_to_the_node_statuses() {
        assert_eq!(ErrorCode::NotFound.http_status(), 404);
        assert_eq!(ErrorCode::NotManaged.http_status(), 409);
        assert_eq!(ErrorCode::Conflict.http_status(), 409);
        assert_eq!(ErrorCode::InvalidId.http_status(), 400);
        assert_eq!(ErrorCode::InvalidInput.http_status(), 400);
    }
}
