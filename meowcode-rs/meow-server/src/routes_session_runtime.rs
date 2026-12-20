//! `GET /session/context`、`GET /session/tools`、`POST /session/checkpoint`
//! （↔ `src/server/server.ts:1404`、`:1448`、`:2352`）。
//!
//! # 数据来源：Node 读内存 runtime，Rust 读盘
//!
//! Node 三条路由都落在 `AgentRuntime` 的常驻状态上；Rust 旁路没有常驻 runtime，
//! 能读的只有 `state.json` 指向的会话文件与进程环境里的 provider 配置（与
//! `/session/{plan,checkpoints,changes}` 同一条来源）。逐项对应：
//!
//! | Node | Rust |
//! |---|---|
//! | `runtime.current` | `state.json` 的 `lastSessionFile`；文件不存在 = 无活跃会话 |
//! | `session.effectiveMessages` | [`meow_core::compaction_hook::effective_messages`] |
//! | `runtime.usageAnchor` | [`meow_core::resume::last_chat_usage_anchor`]（切换会话时 Node 也这么恢复，`runtime.ts:2634`） |
//! | `runtime.activeProvider()` 的 `contextWindow` / `maxTokens` | `MEOWCODE_PROVIDERS` + `MEOWCODE_PROVIDER_ID`（与 `routes_prompt` 同一来源） |
//! | `runtime.getToolDefinitions()`（= `activeTools`） | [`meow_tools::tool_definitions`]（29 条静态定义） |
//! | `runtime.instructions` / `instructionSkills` / `systemSegments` / `effectiveSystemPrompt` | 未装配，见「未做」 |
//!
//! 估算公式本身逐行复刻 `runtime.ts:3157` 的 `getContextUsage()`：真实用量锚点优先、
//! 锚点失效整段估算、`allocateByRatio` 把舍入误差补进最大一项、`messageDetail` 走
//! `breakdownMessages`。纯函数在 [`context_usage`]，路由只负责把上面那张表填进去。
//!
//! # 未做 + 原因
//!
//! 1. **instructions / 技能索引 / system 段**。Node 的这三个输入来自指令装配
//!    （AGENTS.md + 规则 + 记忆 + 技能索引）与 `buildAgentSegments`，Rust 侧还没迁
//!    （`meow-store` 的技能模块自己注明 `buildSkillIndexText` 不在那一批）。所以路由按
//!    「没有 instructions、没有 system 段、技能 0 个」计算：`system` / `skills` / `other`
//!    三项比 Node 小，`usedTokens` 也相应偏小。公式分支没有省略——把这三个输入按 Node
//!    的值传进 [`context_usage`]，输出就与 Node 逐字节一致（单测覆盖了两条分支）。
//! 2. **动态工具**。Node 的 `activeTools` 还包含 `admit`（`governance !== "off"` 的根
//!    runtime 动态追加）、浏览器桥工具与 MCP / 插件动态工具；Rust 旁路没有这些运行时
//!    注册表，`/session/tools` 只报 `meow-tools` 的 29 条静态定义（与
//!    `scripts/rust-tools-contract.mjs` 的 `EXPECTED_TOOL_COUNT` 一致）。定义按 Node 的
//!    `description ?? ""` / `parameters ?? {}` 兜底，键序 `name, description, parameters`。
//! 3. **`usageAnchor` 的失效时机**。Node 在切模型 / 切 provider 时清空锚点
//!    （`runtime.ts:2666` / `:2681` / `:2700`），这一步只改内存、不落盘；Rust 从盘上
//!    重建时会继续用一个 Node 已经丢弃的旧锚点。
//! 4. **`session_busy`**。见 `pending_work`：只看得到排队项与「盘上没收敛的回合」，
//!    看不到正在生成 / 压缩 / 后台任务 / 子 Agent / 待审批（那些是 Node 进程的内存态）。

use std::path::{Component, Path, PathBuf};

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::{get, post};

use meow_context::compaction::{
    ContextUsageAnchor, UsageSource, estimate_context_tokens, should_recommend_compaction,
};
use meow_context::estimate::{
    estimate_messages_tokens, estimate_tokens, estimate_tool_definitions_tokens,
};
use meow_context::js;
use meow_core::compaction_hook::effective_messages;
use meow_core::resume::{last_chat_usage_anchor, open_turn};
use meow_protocol::ErrorBody;
use meow_session::SessionStore;
use meow_session::json::{JsObject, JsString, JsValue};
use meow_snapshot::{SnapshotStore, SnapshotStoreOptions};
use serde_json::Value;

use crate::{AppState, json_response, json_text};

/// 手动检查点的 label 上限（`runtime.ts:4587` 的 `trimmed.slice(0, 100)`）。
const CHECKPOINT_LABEL_MAX: usize = 100;

/// 三条路由。挂进 `lib.rs` 时用 `.merge(routes_session_runtime::router())`。
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/session/context", get(session_context))
        .route("/session/tools", get(session_tools))
        .route("/session/checkpoint", post(session_checkpoint))
}

// ---------------------------------------------------------------------------
// 公共小件
// ---------------------------------------------------------------------------

fn error(status: StatusCode, code: &str, message: impl Into<String>) -> Response {
    json_response(status, &ErrorBody::new(code, message))
}

/// 与 `JSON.stringify` 逐字节一致：`serde_json` 把 `200000.0` 写成 `200000.0`，Node 写
/// `200000`；`NaN` / `Infinity` 在 Node 里是 `null`（`js::number_value` 已经给 `Null`）。
/// 过一遍 `JsValue` 的解析 / 序列化，数字与字符串转义都归一到 JS 口径。
fn js_json(value: &Value) -> Option<String> {
    let text = serde_json::to_string(value).ok()?;
    JsValue::parse(&text).ok()?.stringify()
}

/// serde 形态 → `JsValue`（快照引用等 `meow-snapshot` 的类型用）。
fn to_js_value(value: &Value) -> Option<JsValue> {
    JsValue::parse(&serde_json::to_string(value).ok()?).ok()
}

fn respond_value(value: Value) -> Response {
    match js_json(&value) {
        Some(text) => json_text(StatusCode::OK, text),
        None => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "failed to serialize the response",
        ),
    }
}

/// 会话目录顶层 `.jsonl` 的 `path.resolve` 归一化（不跟随符号链接，Node 也不跟）。
fn normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(component);
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// `state.json` 的 `lastSessionFile`；文件已经不在时视同没有当前会话。
pub(crate) fn current_session_file(state: &AppState) -> Option<PathBuf> {
    meow_store::history::current_session_file(state.inner.catalog.sessions_dir())
        .map(|path| normalize_path(&path))
        .filter(|path| path.is_file())
}

fn load_entries(path: &Path) -> Option<Vec<JsValue>> {
    SessionStore::load(path)
        .ok()
        .map(|store| store.entries().to_vec())
}

/// Node 的 `activeProvider()`（`runtime.ts:10272`）：配置项没被停用就用它，否则第一个启用的，
/// 再否则退回配置项本身；一个都没有时 Node 抛错，`getContextUsage` 捕到后窗口按 `null`。
fn active_provider() -> Option<Value> {
    crate::provider_registry::active_provider()
}

/// `provider.contextWindow ?? null` / `provider?.maxTokens`。
///
/// Node 对非数字原样透传（`"200k"` 会原样进 JSON）；provider 配置由桌面端写入，不是外部
/// 输入，这里按「未知」处理。
fn provider_number(provider: Option<&Value>, key: &str) -> Option<f64> {
    provider?.get(key)?.as_f64()
}

/// JS 的 `??`：缺失（`undefined`）与 `null` 都回退，其余值（含 `""` / `0`）原样保留。
fn nullish_or(value: Option<&Value>, fallback: Value) -> Value {
    match value {
        None | Some(Value::Null) => fallback,
        Some(value) => value.clone(),
    }
}

// ---------------------------------------------------------------------------
// GET /session/context
// ---------------------------------------------------------------------------

/// [`context_usage`] 的入参：Node 从 runtime 内存读，路由从会话文件与 provider 配置重建。
#[derive(Debug, Clone, Copy)]
pub struct ContextUsageInputs<'a> {
    /// `provider.contextWindow ?? null`；`None` = 未知窗口（JSON 里的 `null`）。
    pub context_window: Option<f64>,
    /// `provider?.maxTokens`：压缩软阈值的输出预留。
    pub max_tokens: Option<f64>,
    /// `None` = 没有活跃会话（Node 的 `runtime.current === null`）。
    pub session: Option<ContextSessionInputs<'a>>,
}

/// 一条活跃会话的上下文输入（`runtime.ts:3185-3205` 用到的那些字段）。
#[derive(Debug, Clone, Copy)]
pub struct ContextSessionInputs<'a> {
    /// `session.effectiveMessages`（不含 system 消息）。
    pub effective_messages: &'a [Value],
    /// `runtime.activeTools`：发给模型的工具定义数组。
    pub tools: &'a Value,
    /// `runtime.instructions`：项目规则 / 记忆 / 技能索引拼出来的稳定段。
    pub instructions: Option<&'a str>,
    /// `runtime.instructionSkills.tokens`：instructions 里技能索引那一段的估算。
    pub skill_tokens: f64,
    /// `runtime.instructionSkills.count`。
    pub skill_count: f64,
    /// `runtime.effectiveSystemPrompt`：档位基线提示词。
    pub system_prompt: &'a str,
    /// `runtime.systemSegments`：边界后的增量段（行为段 + 环境段 + 架构图提示词）。
    pub system_segments: &'a [String],
    /// `runtime.usageAnchor`：最近一次服务商上报的真实输入与它覆盖的消息条数。
    pub anchor: Option<ContextUsageAnchor>,
}

/// 五项明细（↔ `ContextBreakdown`，键序就是 JSON 的键序）。
#[derive(Debug, Clone, Copy, PartialEq)]
struct Breakdown {
    system: f64,
    tools: f64,
    skills: f64,
    messages: f64,
    other: f64,
}

impl Breakdown {
    /// `BREAKDOWN_KEYS`：加总顺序必须与 Node 的 reduce 一致（浮点加法不满足结合律）。
    const KEYS: [&'static str; 5] = ["system", "tools", "skills", "messages", "other"];

    const ZERO: Self = Self {
        system: 0.0,
        tools: 0.0,
        skills: 0.0,
        messages: 0.0,
        other: 0.0,
    };

    fn values(&self) -> [f64; 5] {
        [
            self.system,
            self.tools,
            self.skills,
            self.messages,
            self.other,
        ]
    }

    fn from_values(values: [f64; 5]) -> Self {
        Self {
            system: values[0],
            tools: values[1],
            skills: values[2],
            messages: values[3],
            other: values[4],
        }
    }

    fn total(&self) -> f64 {
        self.values().iter().fold(0.0, |sum, value| sum + value)
    }

    fn as_value(self) -> Value {
        js::object(vec![
            (Self::KEYS[0], js::number_value(self.system)),
            (Self::KEYS[1], js::number_value(self.tools)),
            (Self::KEYS[2], js::number_value(self.skills)),
            (Self::KEYS[3], js::number_value(self.messages)),
            (Self::KEYS[4], js::number_value(self.other)),
        ])
    }
}

/// 估算各项之和 → 按比例摊分到真实总量；舍入误差补进最大一项，保证加总一致。
///
/// 对应 `runtime.ts:783` 的模块私有 `allocateByRatio`。
fn allocate_by_ratio(parts: &Breakdown, total: f64) -> Breakdown {
    let values = parts.values();
    let sum = values.iter().fold(0.0, |acc, value| acc + value);
    if sum <= 0.0 || total <= 0.0 {
        return Breakdown::ZERO;
    }
    let mut scaled = values.map(|value| (value / sum * total).round());
    let diff = total - scaled.iter().fold(0.0, |acc, value| acc + value);
    if diff != 0.0 {
        // `reduce((a, b) => (scaled[a] >= scaled[b] ? a : b))`：并列时保留靠前的键。
        let mut best = 0usize;
        for index in 1..scaled.len() {
            if scaled[index] > scaled[best] {
                best = index;
            }
        }
        scaled[best] = js::max(0.0, scaled[best] + diff);
    }
    Breakdown::from_values(scaled)
}

/// `getContextUsage()`（`runtime.ts:3157`），逐字段对齐。
pub fn context_usage(inputs: &ContextUsageInputs<'_>) -> Value {
    let context_window = match inputs.context_window {
        Some(window) => js::number_value(window),
        None => Value::Null,
    };
    let Some(session) = inputs.session else {
        // 没有活跃会话：窗口照报（provider 已配置时），其余全零 / null / false。
        return js::object(vec![
            ("contextWindow", context_window),
            ("usedTokens", js::number_value(0.0)),
            ("source", Value::String("estimate".to_owned())),
            ("breakdown", Breakdown::ZERO.as_value()),
            ("skillCount", js::number_value(0.0)),
            ("messageDetail", Value::Null),
            ("recommendedCompaction", Value::Bool(false)),
        ]);
    };

    let effective = session.effective_messages;
    // `this.instructions ? estimateTokens(this.instructions) : 0`：空串也按 0。
    let instruction_tokens = session
        .instructions
        .map(|text| estimate_tokens(text, None))
        .unwrap_or(0.0);
    // 技能索引包含在 instructions 里：单独拎出来归因，其余规则 / 记忆算「其他」。
    let skill_tokens = js::min(instruction_tokens, session.skill_tokens);
    let segment_tokens = session
        .system_segments
        .iter()
        .fold(0.0, |sum, segment| sum + estimate_tokens(segment, None));
    let estimated = Breakdown {
        system: estimate_tokens(session.system_prompt, None) + segment_tokens,
        tools: estimate_tool_definitions_tokens(session.tools),
        skills: skill_tokens,
        messages: estimate_messages_tokens(effective),
        other: js::max(0.0, instruction_tokens - skill_tokens),
    };
    let message_detail = meow_context::breakdown_messages(effective, None).to_value();
    // 锚点按「请求覆盖到的有效消息数」定位，能精确算出之后新增了多少（工具结果 / 新回合）。
    let anchored = estimate_context_tokens(effective, session.anchor.as_ref());

    let (used_tokens, source, breakdown) = match anchored.source {
        UsageSource::Usage => (
            anchored.tokens,
            "usage",
            allocate_by_ratio(&estimated, anchored.tokens),
        ),
        UsageSource::Estimate => (estimated.total(), "estimate", estimated),
    };
    let recommended = match inputs.context_window {
        Some(window) => should_recommend_compaction(used_tokens, window, inputs.max_tokens),
        None => false,
    };
    js::object(vec![
        ("contextWindow", context_window),
        ("usedTokens", js::number_value(used_tokens)),
        ("source", Value::String(source.to_owned())),
        ("breakdown", breakdown.as_value()),
        ("skillCount", js::number_value(session.skill_count)),
        ("messageDetail", message_detail),
        ("recommendedCompaction", Value::Bool(recommended)),
    ])
}

/// `GET /session/context` → `runtime.getContextUsage()`。
pub async fn session_context(State(state): State<AppState>) -> Response {
    let Some(path) = current_session_file(&state) else {
        let provider = active_provider();
        return respond_value(context_usage(&ContextUsageInputs {
            context_window: provider_number(provider.as_ref(), "contextWindow"),
            max_tokens: provider_number(provider.as_ref(), "maxTokens"),
            session: None,
        }));
    };
    let entries = match tokio::task::spawn_blocking(move || load_entries(&path)).await {
        Ok(Some(entries)) => entries,
        Ok(None) => {
            let provider = active_provider();
            return respond_value(context_usage(&ContextUsageInputs {
                context_window: provider_number(provider.as_ref(), "contextWindow"),
                max_tokens: provider_number(provider.as_ref(), "maxTokens"),
                session: None,
            }));
        }
        Err(_) => {
            return error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                "failed to read the current session",
            );
        }
    };
    // 窗口 / 输出预留取本会话记住的模型（Node 的 runtime.activeProvider），
    // 不是全局激活项；否则旧会话切了模型后占用估算会按错的窗口算。
    let provider = crate::routes_prompt::provider_for_entries(&entries);
    let context_window = provider_number(provider.as_ref(), "contextWindow");
    let max_tokens = provider_number(provider.as_ref(), "maxTokens");

    let effective = effective_messages(&entries);
    let anchor = last_chat_usage_anchor(&entries).map(|anchor| ContextUsageAnchor {
        input_tokens: anchor.input_tokens,
        message_count: anchor.message_count as f64,
    });
    let tools = active_tool_definitions(&state, provider.as_ref()).await;
    // 指令段与增量段同样是 system 的一部分：漏算会让占用估算偏低、压缩阈值偏晚
    // （`runtime.ts:3189`）。装配入口与回合共用 `routes_prompt::system_parts`。
    let (_, cwd) = header_facts(&entries);
    let home = state.inner.home_dir.clone();
    let parts = (!cwd.is_empty()).then(|| {
        let workspace = std::path::PathBuf::from(&cwd);
        let approval_mode = crate::routes_prompt::approval_mode_from(&entries);
        let mut parts =
            crate::routes_prompt::system_parts(&entries, &workspace, &home, &approval_mode);
        crate::routes_prompt::prepend_harness_prompt(&mut parts, &entries, &workspace);
        parts
    });
    let usage = context_usage(&ContextUsageInputs {
        context_window,
        max_tokens,
        session: Some(ContextSessionInputs {
            effective_messages: &effective,
            tools: &tools,
            instructions: parts
                .as_ref()
                .and_then(|parts| parts.instructions.as_deref()),
            skill_tokens: parts
                .as_ref()
                .and_then(|parts| parts.skill_index.as_deref())
                .map(|index| meow_context::estimate::estimate_tokens(index, None))
                .unwrap_or(0.0),
            skill_count: parts
                .as_ref()
                .map(|parts| parts.skill_count as f64)
                .unwrap_or(0.0),
            system_prompt: parts
                .as_ref()
                .map(|parts| parts.baseline.as_str())
                .unwrap_or(""),
            system_segments: parts
                .as_ref()
                .map(|parts| parts.segments.as_slice())
                .unwrap_or(&[]),
            anchor,
        }),
    });
    respond_value(usage)
}

// ---------------------------------------------------------------------------
// GET /session/tools
// ---------------------------------------------------------------------------

/// `getToolDefinitions().map(tool => ({ name, description ?? "", parameters ?? {} }))`。
///
/// 目录来自 `meow-tools`（29 条静态定义，与 Node `toolDefinitions` 逐字节一致）。
pub fn tools_payload(definitions: &Value) -> Value {
    let tools: Vec<Value> = definitions
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .map(|definition| {
            let function = definition.get("function");
            let name = function.and_then(|function| function.get("name"));
            let description = function.and_then(|function| function.get("description"));
            let parameters = function.and_then(|function| function.get("parameters"));
            js::object(vec![
                (
                    "name",
                    // Node 这里是 `tool.function.name`：定义坏了会抛 TypeError，本目录由
                    // `meow-tools` 静态生成，缺名只会出现在构建错误里。
                    nullish_or(name, Value::String(String::new())),
                ),
                (
                    "description",
                    nullish_or(description, Value::String(String::new())),
                ),
                ("parameters", nullish_or(parameters, js::object(Vec::new()))),
            ])
        })
        .collect();
    js::object(vec![("tools", Value::Array(tools))])
}

/// `GET /session/tools` → `{ tools: [{ name, description, parameters }] }`。
///
/// Node 的 `?session=` 只用来挑 runtime；Rust 旁路所有会话共用同一份静态目录，
/// 查询参数因此不参与计算（传什么都回同一份）。
pub async fn session_tools(State(state): State<AppState>) -> Response {
    let provider = current_session_file(&state)
        .and_then(|path| SessionStore::load(&path).ok())
        .and_then(|store| crate::routes_prompt::provider_for_entries(store.entries()));
    respond_value(tools_payload(
        &active_tool_definitions(&state, provider.as_ref()).await,
    ))
}

/// 本会话真正会发给模型的工具目录：`tool_catalog()`（含 web 能力门禁）+ 按会话档位
/// 重写的 `task` + `admit`（治理默认开启）+ 插件三件套，与回合的装配同口径。
/// MCP 动态工具只随宿主的 MCP 注册表存在，路由这层没有那份状态。
async fn active_tool_definitions(state: &AppState, provider: Option<&Value>) -> Value {
    let (catalog, profile_tools) =
        match current_session_file(state).and_then(|path| SessionStore::load(&path).ok()) {
            Some(store) => {
                let provider = provider
                    .cloned()
                    .or_else(|| crate::routes_prompt::provider_for_entries(store.entries()))
                    .unwrap_or(Value::Null);
                let runtime = crate::task_runtime::production(
                    &store,
                    state.inner.catalog.sessions_dir(),
                    provider,
                );
                let profile_tools = runtime.profile_tools.clone();
                (
                    crate::task_runtime::tool_catalog_with_task(&runtime),
                    profile_tools,
                )
            }
            None => (crate::routes_prompt::tool_catalog(), None),
        };
    let mut tools = Value::Array(catalog);
    if let Some(list) = tools.as_array_mut() {
        list.push(meow_core::governance::admit_tool_definition());
        // 插件动态工具排最后，与回合 `host.tools(...)` 同序，同样受档位白名单约束
        list.extend(
            crate::routes_prompt::plugin_tool_definitions_async()
                .await
                .into_iter()
                .filter(|tool| {
                    crate::task_runtime::profile_allows_name(
                        profile_tools.as_deref(),
                        crate::task_runtime::tool_name(tool),
                    )
                }),
        );
    }
    tools
}

// ---------------------------------------------------------------------------
// POST /session/checkpoint
// ---------------------------------------------------------------------------

enum CheckpointError {
    Busy,
    Failed(String),
}

/// `readJsonBody(...).catch(() => ({}))` + `typeof body.label === "string"`：
/// body 坏了照常创建检查点（只是没有 label），空串 / 纯空白等同没有。
fn parse_label(body: &Bytes) -> Option<JsString> {
    if body.is_empty() {
        return None;
    }
    let value: Value = serde_json::from_slice(body).ok()?;
    let text = value.get("label")?.as_str()?;
    let trimmed = js::trim_js(text);
    if trimmed.is_empty() {
        return None;
    }
    // `.slice(0, 100)` 按 UTF-16 码元截断（可能切在代理对中间，只有 JsString 表示得了）。
    Some(JsString::from(trimmed).slice_to(CHECKPOINT_LABEL_MAX))
}

/// `{ ...(trimmed ? { label } : {}), auto: false, fileChanges: [] }`（键序即落盘顺序）。
fn checkpoint_input(label: Option<&JsString>) -> JsValue {
    let mut input = JsObject::new();
    if let Some(label) = label {
        input.set("label", JsValue::String(label.clone()));
    }
    input.set("auto", JsValue::Bool(false));
    input.set("fileChanges", JsValue::Array(Vec::new()));
    JsValue::Object(input)
}

/// 会话头里的 `snapshotOwnerId` / `cwd`（`session-store.ts:401` 的 getter）。
///
/// Node 是 `header.snapshotOwnerId ?? header.id`：只在 null / undefined 时回落，
/// 空串也照用。
fn header_facts(entries: &[JsValue]) -> (String, String) {
    let header = entries.first();
    let text = |key: &str| {
        header
            .and_then(|header| header.get(key))
            .and_then(JsValue::as_string)
            .map(JsString::to_string_lossy)
    };
    let id = text("id").unwrap_or_default();
    let owner_id = text("snapshotOwnerId").unwrap_or_else(|| id.clone());
    (owner_id, text("cwd").unwrap_or_default())
}

/// `readRewindEnvDefaults()`：只有显式 `0` / `false` 关掉快照；其余值（含空串）视为开启。
fn rewind_enabled() -> bool {
    match std::env::var("MEOWCODE_REWIND") {
        Ok(raw) if !raw.trim().is_empty() => {
            let value = raw.trim().to_ascii_lowercase();
            value != "0" && value != "false"
        }
        _ => true,
    }
}

fn positive_env(name: &str) -> Option<f64> {
    let raw = std::env::var(name).ok()?;
    let value: f64 = raw.trim().parse().ok()?;
    (value.is_finite() && value > 0.0).then_some(value)
}

/// `runtime.snapshotFor(session)`（`runtime.ts:4523`）：目录 = `<sessionsDir>/snapshots/<ownerId>`，
/// cwd 取会话头。env 口径与 `/session/rewind` 的 `snapshot_store` 相同。
fn snapshot_store(state: &AppState, owner_id: &str, cwd: &str) -> Option<SnapshotStore> {
    if !rewind_enabled() {
        return None;
    }
    let dir = state
        .inner
        .catalog
        .sessions_dir()
        .join("snapshots")
        .join(owner_id);
    let mut options = SnapshotStoreOptions::new(dir, cwd);
    if let Some(max_mb) = positive_env("MEOWCODE_REWIND_MAX_MB") {
        options.max_blob_bytes = (max_mb * 1024.0 * 1024.0).round().max(64.0 * 1024.0) as u64;
    }
    if let Some(keep) = positive_env("MEOWCODE_REWIND_KEEP") {
        options.keep_checkpoints = keep.round() as usize;
    }
    Some(SnapshotStore::new(options))
}

/// `hasPendingWork(runtime)`（`server.ts:996`）里 Rust 看得见的那两个信号。
///
/// - 本进程里这条会话还有排队项（`promptQueue`，↔ `prompt_queue` 的 `SessionQueue`）；
/// - 盘上最后一个回合还没收尾，并且这条会话在本进程里跑过（有 actor）。
///
/// 第二个条件结合 actor 存在性是因为：进程被杀会留下没有 `turn_end` 的半截回合，而
/// Node 重启后 `isRunning` 是 false，同一份盘上状态不该被当成「还在生成」。
///
/// 看不见的部分：生成中 / 压缩中 / 后台任务 / 子 Agent / 待审批都是 Node 进程的内存态。
fn pending_work(path: &Path, entries: &[JsValue]) -> bool {
    let Some(queue) = crate::routes_prompt::session_queue(path) else {
        return false;
    };
    if !queue.snapshots().is_empty() {
        return true;
    }
    open_turn(entries).is_some()
}

fn append_checkpoint(
    state: &AppState,
    path: &Path,
    label: Option<JsString>,
) -> Result<JsValue, CheckpointError> {
    let mut store =
        SessionStore::load(path).map_err(|failure| CheckpointError::Failed(failure.to_string()))?;
    let entries = store.entries();
    if pending_work(path, entries) {
        return Err(CheckpointError::Busy);
    }
    let (owner_id, cwd) = header_facts(entries);
    let input = checkpoint_input(label.as_ref());

    let mut snapshots = snapshot_store(state, &owner_id, &cwd);
    let has_snapshots = snapshots.is_some();
    // 快照建不起来时 `appendCheckpoint` 的 Promise 会 reject（Node 回 500、不落条目）；
    // 回调签名只能回 `Option`，所以这里退化成「没有快照的检查点」，错误记进日志。
    let mut snapshot_failure: Option<String> = None;
    let appended = {
        let mut build = |checkpoint_id: &str| match snapshots.as_mut() {
            Some(store) => match store.checkpoint(checkpoint_id) {
                Ok(reference) => to_js_value(&reference.to_value()),
                Err(failure) => {
                    snapshot_failure = Some(failure.to_string());
                    None
                }
            },
            None => None,
        };
        if has_snapshots {
            store.append_checkpoint(
                &input,
                Some(&mut build as &mut dyn FnMut(&str) -> Option<JsValue>),
            )
        } else {
            store.append_checkpoint(&input, None)
        }
    };
    if let Some(failure) = &snapshot_failure {
        eprintln!("[meow-server] checkpoint snapshot failed: {failure}");
    }
    let checkpoint = appended.map_err(|failure| CheckpointError::Failed(failure.to_string()))?;
    store
        .flush()
        .and_then(|()| store.close())
        .map_err(|failure| CheckpointError::Failed(failure.to_string()))?;
    Ok(checkpoint)
}

/// `POST /session/checkpoint` → `200 { checkpoint }`。
pub async fn session_checkpoint(State(state): State<AppState>, body: Bytes) -> Response {
    // Node 先判 `runtime.current`（404）再做 hasPendingWork（409），最后才读 body。
    let Some(path) = current_session_file(&state) else {
        return error(StatusCode::NOT_FOUND, "no_session", "No active session.");
    };
    let label = parse_label(&body);
    let result = tokio::task::spawn_blocking(move || append_checkpoint(&state, &path, label)).await;
    let checkpoint = match result {
        Ok(Ok(checkpoint)) => checkpoint,
        Ok(Err(CheckpointError::Busy)) => {
            return error(
                StatusCode::CONFLICT,
                "session_busy",
                "该会话还在生成、排队或等待审批，停止后再创建检查点。",
            );
        }
        Ok(Err(CheckpointError::Failed(message))) => {
            return error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "checkpoint_failed",
                message,
            );
        }
        Err(failure) => {
            return error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "checkpoint_failed",
                failure.to_string(),
            );
        }
    };
    let mut object = JsObject::new();
    object.set("checkpoint", checkpoint);
    match JsValue::Object(object).stringify() {
        Some(text) => json_text(StatusCode::OK, text),
        None => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "checkpoint_failed",
            "failed to serialize the checkpoint",
        ),
    }
}

// ---------------------------------------------------------------------------
// 单测
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn text(value: &Value) -> String {
        js_json(value).expect("serialize")
    }

    #[test]
    fn without_a_session_every_bucket_is_zero_but_the_window_still_reports() {
        let usage = context_usage(&ContextUsageInputs {
            context_window: Some(200_000.0),
            max_tokens: Some(8_192.0),
            session: None,
        });
        assert_eq!(
            text(&usage),
            r#"{"contextWindow":200000,"usedTokens":0,"source":"estimate","breakdown":{"system":0,"tools":0,"skills":0,"messages":0,"other":0},"skillCount":0,"messageDetail":null,"recommendedCompaction":false}"#
        );
        let usage = context_usage(&ContextUsageInputs {
            context_window: None,
            max_tokens: None,
            session: None,
        });
        assert!(text(&usage).starts_with(r#"{"contextWindow":null,"#));
    }

    fn user(content: &str) -> Value {
        serde_json::json!({ "role": "user", "content": content })
    }

    /// 一条 user「hello」= 4（包裹）+ ceil(5/4)=2 → 6。
    #[test]
    fn the_estimate_path_sums_the_five_buckets() {
        let messages = vec![user("hello")];
        let tools = serde_json::json!([]);
        let usage = context_usage(&ContextUsageInputs {
            context_window: Some(200_000.0),
            max_tokens: None,
            session: Some(ContextSessionInputs {
                effective_messages: &messages,
                tools: &tools,
                instructions: None,
                skill_tokens: 0.0,
                skill_count: 0.0,
                system_prompt: "",
                system_segments: &[],
                anchor: None,
            }),
        });
        assert_eq!(
            text(&usage),
            r#"{"contextWindow":200000,"usedTokens":6,"source":"estimate","breakdown":{"system":0,"tools":0,"skills":0,"messages":6,"other":0},"skillCount":0,"messageDetail":{"system":0,"toolResults":[],"userText":6,"assistantText":0,"injected":0,"media":0,"other":0,"total":6},"recommendedCompaction":false}"#
        );
    }

    #[test]
    fn the_usage_anchor_only_counts_messages_after_it() {
        let messages = vec![
            user("hello"),
            serde_json::json!({ "role": "assistant", "content": "hi" }),
        ];
        let tools = serde_json::json!([]);
        let usage = context_usage(&ContextUsageInputs {
            context_window: Some(100_000.0),
            max_tokens: Some(8_192.0),
            session: Some(ContextSessionInputs {
                effective_messages: &messages,
                tools: &tools,
                instructions: None,
                skill_tokens: 0.0,
                skill_count: 0.0,
                system_prompt: "",
                system_segments: &[],
                // 服务商说「这一条历史是 500 token」，之后新增的 assistant「hi」= 4 + ceil(2/4)=1 → 5。
                anchor: Some(ContextUsageAnchor {
                    input_tokens: 500.0,
                    message_count: 1.0,
                }),
            }),
        });
        assert_eq!(
            text(&usage).replace(
                r#""messageDetail":{"system":0,"toolResults":[],"userText":6,"assistantText":5,"injected":0,"media":0,"other":0,"total":11}"#,
                "\"messageDetail\":\"<detail>\""
            ),
            r#"{"contextWindow":100000,"usedTokens":505,"source":"usage","breakdown":{"system":0,"tools":0,"skills":0,"messages":505,"other":0},"skillCount":0,"messageDetail":"<detail>","recommendedCompaction":false}"#
        );
    }

    #[test]
    fn instructions_and_segments_are_attributed_like_node() {
        let messages = vec![user("hello")];
        let tools = serde_json::json!([]);
        let segments = vec!["BEHAVIOUR".to_owned(), "ENVIRONMENT".to_owned()];
        let usage = context_usage(&ContextUsageInputs {
            context_window: None,
            max_tokens: None,
            session: Some(ContextSessionInputs {
                effective_messages: &messages,
                tools: &tools,
                instructions: Some("RULES AND SKILLS"), // 16 字符 → 4
                skill_tokens: 3.0,
                skill_count: 2.0,
                system_prompt: "BASELINE",  // 8 → 2
                system_segments: &segments, // 9 → 3；11 → 3
                anchor: None,
            }),
        });
        assert_eq!(
            text(&usage),
            r#"{"contextWindow":null,"usedTokens":18,"source":"estimate","breakdown":{"system":8,"tools":0,"skills":3,"messages":6,"other":1},"skillCount":2,"messageDetail":{"system":0,"toolResults":[],"userText":6,"assistantText":0,"injected":0,"media":0,"other":0,"total":6},"recommendedCompaction":false}"#
        );
    }

    #[test]
    fn compaction_recommendation_uses_the_window_and_output_reserve() {
        let messages = vec![user("hello")];
        let tools = serde_json::json!([]);
        let build = |window: f64| {
            context_usage(&ContextUsageInputs {
                context_window: Some(window),
                max_tokens: Some(100.0),
                session: Some(ContextSessionInputs {
                    effective_messages: &messages,
                    tools: &tools,
                    instructions: None,
                    skill_tokens: 0.0,
                    skill_count: 0.0,
                    system_prompt: "",
                    system_segments: &[],
                    anchor: Some(ContextUsageAnchor {
                        input_tokens: 500.0,
                        message_count: 1.0,
                    }),
                }),
            })
        };
        assert!(text(&build(500.0)).contains(r#""recommendedCompaction":true"#));
        assert!(text(&build(100_000.0)).contains(r#""recommendedCompaction":false"#));
        // 窗口未知时永远不推荐（Node 的 `!contextWindow` 分支）。
        assert!(text(&build(0.0)).contains(r#""recommendedCompaction":false"#));
    }

    #[test]
    fn a_stale_anchor_falls_back_to_the_full_estimate() {
        let messages = vec![user("hello")];
        let tools = serde_json::json!([]);
        let usage = context_usage(&ContextUsageInputs {
            context_window: None,
            max_tokens: None,
            session: Some(ContextSessionInputs {
                effective_messages: &messages,
                tools: &tools,
                instructions: None,
                skill_tokens: 0.0,
                skill_count: 0.0,
                system_prompt: "",
                system_segments: &[],
                // 覆盖条数越界：压缩 / 裁剪之后的旧锚点，Node 的 `> messages.length` 分支。
                anchor: Some(ContextUsageAnchor {
                    input_tokens: 9_000.0,
                    message_count: 3.0,
                }),
            }),
        });
        assert!(text(&usage).contains(r#""usedTokens":6,"source":"estimate""#));
    }

    #[test]
    fn ratio_allocation_pushes_the_rounding_remainder_into_the_largest_bucket() {
        assert_eq!(
            allocate_by_ratio(
                &Breakdown {
                    system: 1.0,
                    tools: 1.0,
                    skills: 1.0,
                    messages: 1.0,
                    other: 1.0,
                },
                7.0
            ),
            Breakdown {
                // 5 × round(1.4) = 5，差 2 补进第一个最大项（并列取靠前）。
                system: 3.0,
                tools: 1.0,
                skills: 1.0,
                messages: 1.0,
                other: 1.0,
            }
        );
        // 总数为 0 / 负：整份明细归零（`sum <= 0 || total <= 0`）。
        assert_eq!(
            allocate_by_ratio(
                &Breakdown {
                    system: 4.0,
                    ..Breakdown::ZERO
                },
                0.0
            ),
            Breakdown::ZERO
        );
    }

    #[test]
    fn tool_payload_matches_the_node_map_with_nullish_fallbacks() {
        let definitions = serde_json::json!([
            {
                "type": "function",
                "function": {
                    "name": "alpha",
                    "description": "does alpha",
                    "parameters": { "type": "object", "properties": {} }
                }
            },
            { "type": "function", "function": { "name": "beta", "description": null } },
            { "type": "function", "function": { "name": "gamma" } }
        ]);
        assert_eq!(
            text(&tools_payload(&definitions)),
            r#"{"tools":[{"name":"alpha","description":"does alpha","parameters":{"type":"object","properties":{}}},{"name":"beta","description":"","parameters":{}},{"name":"gamma","description":"","parameters":{}}]}"#
        );
    }

    #[test]
    fn the_real_registry_has_the_same_shape_as_node() {
        let payload = tools_payload(&meow_tools::tool_definitions());
        let tools = payload["tools"].as_array().expect("tools is an array");
        assert_eq!(tools.len(), 29);
        assert_eq!(tools.len(), meow_tools::tool_names().len());
        for tool in tools {
            let keys: Vec<&str> = tool
                .as_object()
                .expect("object")
                .keys()
                .map(String::as_str)
                .collect();
            assert_eq!(keys, ["name", "description", "parameters"]);
            assert!(tool["name"].is_string());
            assert!(tool["description"].is_string());
            assert!(tool["parameters"].is_object());
        }
        assert_eq!(tools[0]["name"], "list_dir");
    }

    fn body(text: &str) -> Bytes {
        Bytes::copy_from_slice(text.as_bytes())
    }

    #[test]
    fn checkpoint_labels_are_trimmed_and_clipped_at_utf16_units() {
        assert_eq!(
            parse_label(&body(r#"{"label":"  阶段完成  "}"#)),
            Some(JsString::from("阶段完成"))
        );
        assert_eq!(parse_label(&body(r#"{"label":"   "}"#)), None);
        assert_eq!(parse_label(&body(r#"{"label":123}"#)), None);
        assert_eq!(parse_label(&body(r#"{"label":null}"#)), None);
        assert_eq!(parse_label(&body("not json")), None);
        assert_eq!(parse_label(&Bytes::new()), None);
        // 120 个汉字 → 前 100 个码元。
        let long = format!(r#"{{"label":"{}"}}"#, "字".repeat(120));
        let label = parse_label(&body(&long)).expect("label");
        assert_eq!(label.len(), 100);
        // 代理对可能被劈开：JsString 保留孤立代理，Node 的 slice 也是这样。
        let emoji = format!(r#"{{"label":"{}"}}"#, "😀".repeat(60));
        let label = parse_label(&body(&emoji)).expect("label");
        assert_eq!(label.len(), 100);
    }

    #[test]
    fn numbers_are_written_like_json_stringify() {
        assert_eq!(
            text(&js::object(vec![("a", js::number_value(200_000.0))])),
            r#"{"a":200000}"#
        );
        assert_eq!(
            text(&js::object(vec![
                ("a", js::number_value(f64::INFINITY)),
                ("b", js::number_value(1.5)),
            ])),
            r#"{"a":null,"b":1.5}"#
        );
    }
}
