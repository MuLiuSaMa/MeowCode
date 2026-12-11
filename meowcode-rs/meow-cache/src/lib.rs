//! meow-cache：前缀缓存诊断的**状态层**（↔ `src/agent/runtime.ts` 的 `noteRequestStart` /
//! `rebaseRequestMeta` 与 `recordUsage` 里的诊断块）。
//!
//! 为什么这个 crate 只有这么点东西 —— 三层分工必须说清楚，否则很容易在别处再实现一遍：
//! - **纯函数层**在 `meow-context`：分段指纹的计算（`fingerprint_tools` / `prefix_hash` /
//!   `prefix_request_key`）、`diff_prefix`、`prefix_change_segments`、`classify_cache`、
//!   `resolve_min_cacheable_tokens`。本 crate 只调用，不复制，也不重新发明哈希。
//! - **缓存计划**在 `meow-providers::cache_plan`：断点打在哪、TTL 定档、画像识别。
//!   本 crate 只把调用方算好的计划元信息（profile / ttl / breakpoints / sessionKey）
//!   记进快照，用于排除配置漂移，**不参与**「内容前缀是否变化」的判定。
//! - **本 crate** 负责「跟谁比、什么时候比、结论怎么出去」：按「会话 × provider」存
//!   上一轮基线（LRU 16）、hook 改写后换基线、切会话保留基线、以及把 `usage` 折算成
//!   `cacheState` / `cacheReason` 的那几条优先级（原因覆盖 → 命中优先 → 状态去重）。
//!
//! 契约：`scripts/rust-cache-contract.mjs record` 从 `dist/agent/cache-diagnostics.js`
//! （外加 `tool-catalog.js` 的工具指纹与 `prompt-trajectory.js` 的同一份 sha1 截断）
//! 录制多轮请求矩阵到 `meowcode-rs/fixtures/cache/prefix-cases.json`，
//! `tests/prefix_contract.rs` 逐字节回放。
//!
//! 未移植（都是 side effect，不是诊断口径）：`console.warn` 的两行日志、
//! `lastPrefixChangeReason` 的**写入方**（工具目录刷新在别的 crate，这里只提供
//! [`CacheDiagnostics::set_reason_override`] 接收）。

mod diagnostics;
mod snapshot;

pub use diagnostics::{
    CacheDiagnostics, CacheReport, PLUGIN_REWRITE_SEGMENT, PREFIX_META_LIMIT, UsageReport,
};
// 只暴露状态层与「system 段怎么切」这条边界规则；指纹 / 键的拼装是实现细节，
// 对外想要指纹直接用 `meow_context::prefix` 的同名函数。
pub use snapshot::{RequestInput, RequestPrefix, system_texts};
