//! 上下文估算与压缩阈值（对齐 `src/agent/context.ts`）。
//!
//! 移植范围（与 Node 的导出同名同口径）：
//! - 估算：[`estimate_tokens`] / [`estimate_json_tokens`] / [`estimate_document_tokens`] /
//!   [`estimate_message_tokens`] / [`estimate_messages_tokens`] /
//!   [`estimate_tool_definitions_tokens`] / [`estimate_request_input_tokens`] /
//!   [`estimate_context_tokens`]
//! - 拆解：[`breakdown_messages`]（看板用的按角色 / 工具名归因）
//! - 阈值：[`compaction_trigger_tokens`] / [`should_recommend_compaction`] /
//!   [`clamp_output_tokens`]（后者依赖 `output-budget.ts` 的 [`resolve_output_budget`]）
//! - 整形：[`repair_tool_pairs`] / [`build_message_units`] /
//!   [`is_compaction_carrier`] / [`is_injected_user_message`]
//! - 裁剪：[`trim_messages`] / [`shrink_tool_outputs`] / [`collect_old_tool_outputs`]
//! - 压缩：[`extract_compaction_summary`] / [`build_compaction_instruction`] /
//!   [`compaction_summary_max_tokens`] / [`build_summary_request_messages`] /
//!   [`compaction_summary_message`] / [`summary_budget`] / [`fit_summary_input`]
//!   （四级降级梯：`collapse_old_tool_outputs` / `keep_conversation_text` /
//!   `drop_oldest_until_fit`）
//! - 工具纪要：[`select_tool_digest_outputs`] / [`build_tool_digest_items`] /
//!   [`tool_digest_max_tokens`] / [`parse_tool_digests`]（第二层压缩的纯函数部分）
//! - 前缀快照：[`PrefixSnapshot`] / [`diff_prefix`] / [`prefix_change_segments`] /
//!   [`sha1_hex`] / [`prefix_hash`] / [`fingerprint_tools`] / [`prefix_request_key`]
//! - 报错：[`PromptTooLargeError`]
//!
//! 输入一律是 `serde_json::Value`（消息形状见 `src/agent/types.ts` 的 `ChatMessage`），
//! 输出结构用 [`js::object`] 按 Node 的对象字面量顺序拼出来 —— 这些数会进
//! 「是否压缩」「promptCacheKey 是否丢弃」「max_tokens 钳制」的判定，差 1 就改变行为，
//! 因此全链路用 f64 复刻 JS 的 `Number` 语义（`Math.ceil` / `Math.floor` / NaN 传播），
//! 字符串长度按 UTF-16 码元计。
//!
//! 刻意没有移植的导出（不在本批范围内）：`toAnthropicToolUse` / `safeParse`；
//! `summarizeToolOutputs` / `createCompactionSummary` 的**网络部分**留给 `meow-core`
//! 的接线批次，本 crate 只提供它们的前处理与解析（见「工具纪要」）。
//!
//! 已知偏差（Node 的异常路径，Rust 侧一律按「没有」处理）：
//! - `document.data` 缺省时 Node 抛 `TypeError`（读 `undefined.length`），这里按空串算；
//! - `call.function` / `message.native` 缺省同理；
//! - 非字符串的 `function.name` / thinking 块字段在 Node 里会算出 NaN，这里按空串算。

pub mod breakdown;
pub mod budget;
pub mod cache_diagnostics;
pub mod compaction;
pub mod estimate;
pub mod js;
pub mod messages;
pub mod prefix;
pub mod projection;
pub mod shape;
pub mod tool_budget;
pub mod trim;

pub use breakdown::{MessageBreakdown, ToolResultEntry, breakdown_messages};
pub use budget::{
    BudgetSource, CONTEXT_SAFETY_TOKENS, DEFAULT_MAX_OUTPUT_TOKENS, MIN_OUTPUT_TOKENS,
    OutputBudget, clamp_output_tokens, resolve_output_budget,
};
pub use cache_diagnostics::{
    ApiFormat, CACHE_MIN_INPUT_TOKENS, CacheObservation, CacheOptions, CacheState, CacheTtl,
    CacheVerdict, TTL_MS_1H, TTL_MS_5M, classify_cache, resolve_min_cacheable_tokens,
};
pub use compaction::{
    COMPACTION_OUTPUT_RESERVE_CAP, COMPACTION_RESERVE_MIN_TOKENS, COMPACTION_RESERVE_SHARE,
    COMPACTION_WARNING_RATIO, ContextUsageAnchor, ContextUsageEstimate, SUMMARY_OMITTED_NOTE,
    TOOL_DIGEST_DEFAULT_WINDOW, TOOL_DIGEST_ENTRY_CHARS, TOOL_DIGEST_MAX_CHARS,
    TOOL_DIGEST_SYSTEM_PROMPT, UsageSource, build_compaction_instruction,
    build_summary_request_messages, build_tool_digest_items, collapse_old_tool_outputs,
    compaction_instruction, compaction_summary_max_tokens, compaction_summary_message,
    compaction_system_prompt, compaction_trigger_tokens, drop_oldest_until_fit,
    estimate_context_tokens, estimate_request_input_tokens, extract_compaction_summary,
    fit_summary_input, insert_compaction_summary, keep_conversation_text, parse_tool_digests,
    select_tool_digest_outputs, should_recommend_compaction, summary_budget,
    tool_digest_max_tokens,
};
pub use estimate::{
    DEFAULT_CHARS_PER_TOKEN, DOCUMENT_FALLBACK_TOKENS_PER_BASE64_MB, DOCUMENT_TOKEN_ESTIMATE,
    DOCUMENT_TOKENS_PER_PAGE, IMAGE_TOKEN_ESTIMATE, JSON_CHARS_PER_TOKEN, MESSAGE_OVERHEAD_TOKENS,
    PromptTooLargeError, estimate_document_tokens, estimate_json_tokens, estimate_message_tokens,
    estimate_messages_tokens, estimate_tokens, estimate_tool_definitions_tokens,
};
pub use messages::{
    SHRINK_KEEP_RECENT_UNITS, SHRINK_MAX_CHARS, build_message_units, is_compaction_carrier,
    is_injected_user_message, repair_tool_pairs,
};
pub use prefix::{
    PrefixDiff, PrefixSnapshot, ToolChange, diff_prefix, fingerprint_tools, prefix_change_segments,
    prefix_hash, prefix_request_key, sha1_hex,
};

pub use projection::{
    ATTACHMENT_HYSTERESIS_TARGET_BYTES, ATTACHMENT_HYSTERESIS_TRIGGER_BYTES,
    KEEP_THINKING_USER_TURNS, MAX_USER_DOCUMENT_MESSAGES_IN_CONTEXT,
    MAX_USER_IMAGE_MESSAGES_IN_CONTEXT, ProjectionOptions, project_anthropic_thinking,
    project_attachments_hysteresis, project_for_main_path, project_for_request,
    project_user_documents, project_user_images, retained_thinking_boundary, strip_thinking_before,
};
pub use trim::{
    ShrinkOptions, ShrinkResult, ToolOutputRef, collect_old_tool_outputs, shrink_tool_outputs,
    trim_messages,
};
