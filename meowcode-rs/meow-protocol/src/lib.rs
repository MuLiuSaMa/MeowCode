//! meow-protocol：agent server 线上契约里「只读旁路」用到的类型。
//!
//! 这些结构必须与 Node 端的手写 TS 类型逐字段一致
//! （`src/agent/session-store.ts`、`src/agent/session-search.ts`）：
//! - 字段顺序就是 JSON 输出顺序（serde 按声明序输出），与 Node 的对象字面量顺序对齐；
//! - 可选字段用 `skip_serializing_if`，对应 Node 的条件展开，不能输出 `null`。
//!
//! 防漂移靠三层，改这里的类型会同时触发：
//! 1. `cargo test -p meow-protocol`：ts-rs 生成 TS 绑定、schemars 生成 JSON Schema，
//!    与仓库内的快照比对（`bindings/`、`schema/`）；
//! 2. `bindings/parity.ts`：生成的 TS 类型与手写 TS 类型互相可赋值（tsc 检查）；
//! 3. `meow-server` 的契约测试：与 Node 服务端录制的真实响应逐字段相等。

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

// 线上整数一律用 u32：ts-rs 把 64 位整数映射成 `bigint`，而 Node 端是 `number`；
// 计数、偏移、条数都远用不到 2^32。SSE 序号不导出 TS，留在 u64。
/// 与 desktop/package.json 的版本保持一致；契约测试会用它比对 `/global/health`。
pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

/// 会话目录与影子索引的格式版本（`index.json`、`.search/*.json` 的 `version`）。
pub const INDEX_VERSION: u32 = 1;

/// 全文检索：查询长度上限（UTF-16 码元），超出返回 400。
pub const MAX_QUERY_CHARS: usize = 200;
/// 全文检索：默认与最大命中条数。
pub const DEFAULT_LIMIT: usize = 20;
pub const MAX_LIMIT: usize = 50;

/// SSE 重放缓冲的容量上限：条数与总字符数，任一超限就从最旧的开始丢。
pub const SSE_REPLAY_MAX_EVENTS: usize = 5_000;
pub const SSE_REPLAY_MAX_CHARS: usize = 4_000_000;
/// SSE 心跳间隔（秒）：注释帧，只为让两端及时发现半开连接。
pub const SSE_HEARTBEAT_SECS: u64 = 15;

// ---------------------------------------------------------------------------
// 会话列表（GET /sessions）
// ---------------------------------------------------------------------------

/// 独立 worktree 元数据；侧栏归组与分支标识用。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct SessionWorktree {
    /// 用户选的项目目录（可能只是仓库子目录）
    pub source_cwd: String,
    /// git 仓库根
    pub repo_root: String,
    /// worktree 根
    pub path: String,
    pub branch: String,
    /// 创建时的 HEAD
    pub base_sha: String,
    pub created_at: String,
}

/// 会话列表里的一行。字段顺序即 Node 的输出顺序：`{ ...summary, filePath }`。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct SessionSummary {
    pub id: String,
    pub cwd: String,
    pub created_at: String,
    /// 最后一条消息的时间；会话列表按它倒序
    pub updated_at: String,
    /// AI 生成或用户手动设置的标题；还没生成过则为 null
    pub title: Option<String>,
    /// 会话里的消息条数；0 = 还没发过消息
    pub message_count: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub worktree: Option<SessionWorktree>,
    pub file_path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct SessionsResponse {
    pub sessions: Vec<SessionSummary>,
}

// ---------------------------------------------------------------------------
// 全文检索（GET /sessions/search）
// ---------------------------------------------------------------------------

/// 可检索的消息角色：只有 user / assistant 的字符串正文进索引。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "lowercase")]
#[ts(export)]
pub enum SearchRole {
    User,
    Assistant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct OffsetRange {
    pub start: u32,
    pub end: u32,
}

/// 命中片段。`start` / `end` 是相对片段文本的 UTF-16 码元偏移，前端据此切 `<mark>`。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct SearchSnippet {
    pub text: String,
    pub ranges: Vec<OffsetRange>,
    pub prefix: bool,
    pub suffix: bool,
    /// JSONL 里 type:"message" 条目的序号，与 /session/messages 的下标严格一致
    pub message_index: u32,
    pub role: SearchRole,
}

/// 命中前后的上下文消息：给 agent 工具用，UI 搜索默认不生成。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct SearchContextMessage {
    pub role: SearchRole,
    pub text: String,
    pub message_index: u32,
    /// 是否为命中的那条消息
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub matched: Option<bool>,
    /// 原文超过截断上限
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub truncated: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct SessionSearchHit {
    pub session_id: String,
    pub file_path: String,
    pub title: Option<String>,
    pub cwd: String,
    pub created_at: String,
    pub title_match: bool,
    pub total_matches: u32,
    pub snippets: Vec<SearchSnippet>,
    /// 仅当调用方要求 hydrate 且该命中在前 N 条内时提供
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub context: Option<Vec<SearchContextMessage>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct SearchResult {
    pub query: String,
    pub hits: Vec<SessionSearchHit>,
    pub scanned: u32,
    /// 无法解析 header 的会话文件数
    pub skipped: u32,
    /// 本次调用重建了索引的会话数
    pub reindexed: u32,
    pub truncated: bool,
}

// ---------------------------------------------------------------------------
// 会话历史（GET /session/messages）
// ---------------------------------------------------------------------------

/// `/session/messages` 的响应。载荷是多态的消息结构与会话条目的投影，这里原样透传 JSON：
/// 不做 ts-rs / Schema 导出，一致性由契约测试守（`meow-server/tests/contract.rs`）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionMessagesResponse {
    pub messages: Vec<serde_json::Value>,
    /// 最近一次带摘要的压缩点 `{ messageIndex, summary }`；没有则 null
    pub compaction: serde_json::Value,
    pub compactions: Vec<serde_json::Value>,
    pub checkpoints: Vec<serde_json::Value>,
    /// 按回合聚合的文件改动：历史回放时在每轮末尾重建「已编辑 N 个文件」卡片
    pub turn_changes: Vec<serde_json::Value>,
    /// 按回合的运行耗时：历史回放时在每轮末尾显示运行时间
    pub turn_durations: Vec<serde_json::Value>,
    /// 每次模型调用的用量样本：右侧命中率曲线
    pub usage_samples: Vec<serde_json::Value>,
    pub compaction_quality: serde_json::Value,
}

impl SessionMessagesResponse {
    /// 没有活动会话时的响应（Node 端在 runtime.current 为空时返回的形状）。
    pub fn empty() -> Self {
        Self {
            messages: Vec::new(),
            compaction: serde_json::Value::Null,
            compactions: Vec::new(),
            checkpoints: Vec::new(),
            turn_changes: Vec::new(),
            turn_durations: Vec::new(),
            usage_samples: Vec::new(),
            compaction_quality: serde_json::Value::Null,
        }
    }
}

// ---------------------------------------------------------------------------
// 跨会话记忆（GET/DELETE /memory、GET/PUT/DELETE /memory/file）
// ---------------------------------------------------------------------------

/// 记忆列表的一行，与 `src/agent/memory.ts` 的 `MemoryItem` 同形。
///
/// `created` / `mtime` 在 Node 端是 `null` 而不是「省略」，所以这里不能用
/// `skip_serializing_if`——输出必须是显式的 `null`。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[ts(export)]
pub struct MemoryItem {
    pub name: String,
    pub description: String,
    /// frontmatter 里的创建日期（YYYY-MM-DD）；缺 frontmatter 时为 null
    pub created: Option<String>,
    /// 文件 mtime（ISO）；文件读不到时为 null
    pub mtime: Option<String>,
}

/// `GET /memory`：`{ user, project }`，两层各一份列表。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[ts(export)]
pub struct MemoryListResponse {
    pub user: Vec<MemoryItem>,
    pub project: Vec<MemoryItem>,
}

/// `DELETE /memory`：`{ scope, cleared }`，`cleared` 是被清掉的条目数。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[ts(export)]
pub struct MemoryClearResponse {
    pub scope: String,
    pub cleared: u32,
}

/// `GET /memory/file`：`{ name, scope, content, created }`。
/// `content` 是文件原文（含 frontmatter）；`description` 不在响应里。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[ts(export)]
pub struct MemoryFileResponse {
    pub name: String,
    pub scope: String,
    pub content: String,
    pub created: Option<String>,
}

/// `PUT` / `DELETE /memory/file` 的成功响应。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[ts(export)]
pub struct MemoryWriteResponse {
    pub success: bool,
}

// ---------------------------------------------------------------------------
// 项目规则（GET /rules、GET /rules/file）
// ---------------------------------------------------------------------------

/// 规则列表的一行，与 `src/agent/rules.ts` 的 `RuleSummary` 同形。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[ts(export)]
pub struct RuleSummary {
    pub name: String,
    /// 第一个 Markdown 标题；没有标题时用文件名
    pub title: String,
    /// 文件字节数
    pub size: u32,
    /// 文件 mtime（ISO）；文件丢失时为 null
    pub mtime: Option<String>,
}

/// 单条规则原文，与 `src/agent/rules.ts` 的 `RuleRecord` 同形。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[ts(export)]
pub struct RuleRecord {
    pub name: String,
    pub content: String,
    pub mtime: Option<String>,
}

/// `GET /rules`：`{ rules: RuleSummary[] }`。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[ts(export)]
pub struct RulesResponse {
    pub rules: Vec<RuleSummary>,
}

// ---------------------------------------------------------------------------
// 主 Agent 架构图（GET /harness/list、DELETE /harness/architecture）
// ---------------------------------------------------------------------------

/// 左栏「主 Agent」列表项，与 `src/agent/harness-document.ts` 的同名类型同形。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[ts(export)]
pub struct HarnessArchitectureSummary {
    pub id: String,
    /// 自定义架构的显示名；内置三档为 null（前端用本地档位中文名）
    pub name: Option<String>,
    pub builtin: bool,
}

/// `GET /harness/list`：`{ workspace, architectures }`。`workspace` 是解析后的绝对路径。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[ts(export)]
pub struct HarnessListResponse {
    pub workspace: String,
    pub architectures: Vec<HarnessArchitectureSummary>,
}

/// `DELETE /harness/architecture`：`{ workspace, id, deleted: true }`。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[ts(export)]
pub struct HarnessDeleteResponse {
    pub workspace: String,
    pub id: String,
    pub deleted: bool,
}

// ---------------------------------------------------------------------------
// 模型流的入站结果（meow-providers 的 replay 产出）
// ---------------------------------------------------------------------------

/// 一段 token 用量，与 `src/agent/types.ts` 的 `TokenUsage` 同形。
///
/// 五个字段都可缺省：Node 端用条件展开，`undefined` 的字段不出现在 JSON 里（与 `null` 不同）。
///
/// 数值按 JS 的 number 语义参与运算（`Math.max` / `Math.min` / 相等比较），所以推导过程用 f64；
/// 落盘时用 `u32`——线上整数一律 u32（ts-rs 把 64 位整数映射成 `bigint`，Node 端是 `number`）。
/// token 数按定义是非负整数，负数只会是服务商报错：那时 Rust 夹到 0，Node 原样输出。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct TokenUsage {
    /// 总输入（含缓存读写）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub input_tokens: Option<u32>,
    /// 既没命中也没写入缓存的输入；命中率的分母靠它跨协议对齐
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub uncached_input_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub output_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub cache_read_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub cache_write_tokens: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct ToolCallFunction {
    pub name: String,
    pub arguments: String,
}

/// 与 `src/agent/types.ts` 的 `ToolCall` 同形。
///
/// `type` 恒为 `"function"`；Node 端的类型是字面量而不是 `string`，ts-rs 没法把 `String`
/// 收窄成字面量，所以 `bindings/parity.ts` 不对 `ToolCall` 做同形检查——序列化的 `"type":
/// "function"` 由 provider 的 replay 契约测试逐字节守住。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct ToolCall {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub function: ToolCallFunction,
}

/// 助手消息：有工具调用时 `content` 是 `null`，`tool_calls` 只在有调用时出现。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct AssistantMessage {
    pub role: String,
    pub content: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub reasoning: Option<String>,
    /// 只有 Anthropic 协议会有；缺省不出现（不是 `null`）。
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "anthropic_thinking"
    )]
    #[ts(optional, rename = "anthropic_thinking")]
    pub anthropic_thinking: Option<Vec<AnthropicThinkingBlock>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "tool_calls"
    )]
    #[ts(optional, rename = "tool_calls")]
    pub tool_calls: Option<Vec<ToolCall>>,
}

/// 一段思考块，只有 Anthropic 协议产出。与 `AnthropicThinkingBlock` 同形。
///
/// 两种形态：`thinking`（文本 + 签名）与 `redacted_thinking`（只有 data）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[ts(export)]
pub struct AnthropicThinkingBlock {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub thinking: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub signature: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub data: Option<String>,
}

/// 一次模型流的结果，与 `StreamCompletionResult` 的前三个字段同形。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct StreamOutcome {
    pub message: AssistantMessage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub usage: Option<TokenUsage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub finish_reason: Option<String>,
    /// 只有 `openai-responses` 的增量链会有：本次响应被 `store:true` 留存时回传，
    /// 调用方据此决定是否续接 `previous_response_id`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub response_id: Option<String>,
}

// ---------------------------------------------------------------------------
// 健康检查与错误
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct HealthResponse {
    pub healthy: bool,
    pub version: String,
}

/// 与 Node 的 `sendError` 同形：`{ error: { code, message } }`。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct ErrorBody {
    pub error: ErrorDetail,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export)]
pub struct ErrorDetail {
    pub code: String,
    pub message: String,
}

impl ErrorBody {
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            error: ErrorDetail {
                code: code.to_owned(),
                message: message.into(),
            },
        }
    }
}

// ---------------------------------------------------------------------------
// SSE（GET /event）：服务端主动发的两种协议帧
// ---------------------------------------------------------------------------

/// 连接建立后的第一帧：不带 id，不占序号。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ServerConnected {
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub version: String,
    pub last_seq: u64,
}

impl ServerConnected {
    pub fn new(version: &str, last_seq: u64) -> Self {
        Self {
            kind: "server.connected",
            version: version.to_owned(),
            last_seq,
        }
    }
}

/// 客户端游标对不上时的整流帧：`reason` 为 gap（重放缓冲已淘汰）或 restart（服务端已重启）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ServerResync {
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub reason: &'static str,
    pub last_seq: u64,
    pub seq: u64,
}

impl ServerResync {
    pub fn new(reason: &'static str, last_seq: u64) -> Self {
        Self {
            kind: "server.resync",
            reason,
            last_seq,
            seq: last_seq,
        }
    }
}

// ---------------------------------------------------------------------------
// 进程控制协议：与 desktop/main.cjs 之间，一行一条 JSON
// ---------------------------------------------------------------------------

/// Rust 进程 → 主进程（stdout）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum ServerMessage {
    /// 端口已就绪。对应 Node 端 `process.send({ type: "ready", url, version })`。
    Ready { url: String, version: String },
    /// 资源快照，perf-monitor 每 10s 要一次。字段名必须与 Node 端服务端回传的完全一致
    /// （`desktop/perf-monitor.cjs` 只认 `rssMB`）；驼峰化会把 MB 变成 Mb，所以显式改名。
    Perf {
        #[serde(rename = "rssMB")]
        rss_mb: f64,
        #[serde(rename = "privateMB")]
        private_mb: f64,
        /// 距上次采样的 CPU 占用（单核口径，百分比）
        cpu: f64,
    },
}

/// 主进程 → Rust 进程（stdin）。无法识别的行忽略。
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum ControlMessage {
    Perf,
    /// 优雅关停：对应 Node 端的 IPC `{ type: "shutdown" }`。
    Shutdown,
    /// 主进程把 Node 侧的事件原样转进来（主路模式下渲染层只连 Rust 的 `/event`，
    /// Node 剩下的插件宿主仍会发 `plugins_changed` 之类的帧）。
    Emit {
        event: serde_json::Value,
    },
    /// 薄 Node 插件宿主的地址：Node 就绪后由主进程发；Node 退出 / 重启时改发 null。
    Peer {
        url: Option<String>,
    },
}
