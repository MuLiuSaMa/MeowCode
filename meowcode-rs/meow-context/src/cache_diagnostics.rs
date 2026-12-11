//! 前缀缓存命中诊断（对齐 `src/agent/cache-diagnostics.ts`）。
//!
//! OpenAI 兼容网关没有 `cache_control`，TTL 与逐出完全由服务端决定。本地能做的只有：
//! 用「前缀指纹 + 空闲时长 + 服务商报告」判断这次 0 命中到底是我们自己改了前缀、
//! 服务端逐出、还是服务商根本不报告/不支持缓存。
//!
//! 移植范围（行号指 `src/agent/cache-diagnostics.ts`）：
//! - [`classify_cache`] ↔ `classifyCache`（:65-110）
//! - [`resolve_min_cacheable_tokens`] ↔ `resolveMinCacheableTokens`（:31-43）：
//!   `options.minCacheableTokens` 的正常来源
//! - [`CACHE_MIN_INPUT_TOKENS`]（:22）、[`TTL_MS_5M`] / [`TTL_MS_1H`]（:40-43）
//!
//! 契约：`scripts/rust-cache-contract.mjs` 从 `dist/agent/cache-diagnostics.js` 录制
//! 输入矩阵与 `JSON.stringify` 输出（`meowcode-rs/fixtures/cache/cases.json`），
//! `tests/cache_contract.rs` 逐字节回放。返回对象的字段缺省即不出现（不是 `null`），
//! 键序固定为 `state` → `reason`。
//!
//! 未移植：`diffPrefix` / `prefixChangeSegments`（`changedSegments` 由调用方给出）、
//! `PrefixSnapshot` / `PrefixDiff` 类型。
//!
//! 类型层收紧（不进契约）：Node 的入参是 TS 类型而非运行时校验 —— 字符串
//! `cacheReadTokens` 会走 `typeof !== "number"` 报 `not_reported`，非字符串的
//! `changedSegments` 会被 `join` 强制转换。Rust 用 `Option<f64>` / `Vec<String>`
//! 表达同一份契约，类型外输入在反序列化阶段就被拒绝。

use serde::{Deserialize, Serialize};

/// 缺省最小可缓存输入量（`src/agent/cache-diagnostics.ts:22`）。
///
/// 官方按模型分档（Anthropic 512 / 1024 / 2048 / 4096，OpenAI 系 1024 桶），
/// 用单一常量会在两头误判；这里只作未识别模型的保守回落，正常路径走
/// [`resolve_min_cacheable_tokens`]。
pub const CACHE_MIN_INPUT_TOKENS: f64 = 2048.0;

/// `TTL_MS["5m"]`（`src/agent/cache-diagnostics.ts:40-43`）。
pub const TTL_MS_5M: f64 = 300_000.0;

/// `TTL_MS["1h"]`（`src/agent/cache-diagnostics.ts:40-43`）。
pub const TTL_MS_1H: f64 = 3_600_000.0;

/// 三个出站协议的判别值（`src/agent/types.ts:465` 的 `ApiFormat`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub enum ApiFormat {
    #[serde(rename = "anthropic-messages")]
    AnthropicMessages,
    #[serde(rename = "openai-chat-completions")]
    OpenAiChatCompletions,
    #[serde(rename = "openai-responses")]
    OpenAiResponses,
}

impl ApiFormat {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AnthropicMessages => "anthropic-messages",
            Self::OpenAiChatCompletions => "openai-chat-completions",
            Self::OpenAiResponses => "openai-responses",
        }
    }
}

/// 声明的前缀缓存 TTL 档（`cache-diagnostics.ts:38-43` 的 `"5m" | "1h"`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub enum CacheTtl {
    #[serde(rename = "5m")]
    FiveMinutes,
    #[serde(rename = "1h")]
    OneHour,
}

impl CacheTtl {
    /// 该档位的毫秒数；超过即服务端缓存不可读回。
    pub fn millis(self) -> f64 {
        match self {
            Self::FiveMinutes => TTL_MS_5M,
            Self::OneHour => TTL_MS_1H,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::FiveMinutes => "5m",
            Self::OneHour => "1h",
        }
    }
}

/// 前缀缓存诊断状态（`src/agent/types.ts:12` 的 `CacheState`）。
///
/// 线上形态与 `meow-events` 的同名枚举一致（`warm` / `cold` / `evicted` /
/// `unsupported` / `unknown`）；两个 crate 之间转换是一行 `match`。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CacheState {
    #[serde(rename = "warm")]
    Warm,
    #[serde(rename = "cold")]
    Cold,
    #[serde(rename = "evicted")]
    Evicted,
    #[serde(rename = "unsupported")]
    Unsupported,
    #[serde(rename = "unknown")]
    Unknown,
}

/// 一次请求的缓存观测（`cache-diagnostics.ts:45-63` 的 `CacheObservation`）。
///
/// 可选数字用 `Option<f64>`：`None` 对应 `undefined`/`null`（服务商未报告），
/// 与明确的 `Some(0.0)` 区分。字段名按 TS 声明顺序、线上名用 camelCase。
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CacheObservation {
    pub protocol: ApiFormat,
    pub cache_ttl: Option<CacheTtl>,
    /// `None` = 服务商未报告；`Some(0.0)` = 明确报告 0。
    pub cache_read_tokens: Option<f64>,
    pub cache_write_tokens: Option<f64>,
    pub input_tokens: Option<f64>,
    /// 本请求相对上一次请求，工具 + system 指纹是否变化。
    pub prefix_changed: bool,
    /// 变化落在哪几段（`tools` / `system[1]` / `system_count`）。
    pub changed_segments: Option<Vec<String>>,
    /// 本 provider 之前是否发过相同前缀的请求（缓存已有机会写入）。
    pub had_same_prefix_before: bool,
    /// 距该 provider 上一次请求的空闲时长。
    pub idle_ms: f64,
}

/// `classifyCache` 的第二个参数（`cache-diagnostics.ts:67`）。
///
/// `None` 与 TS 的 `options?.minCacheableTokens ?? CACHE_MIN_INPUT_TOKENS` 同义：
/// 缺省、`null`、对象里没有该键都回落到 [`CACHE_MIN_INPUT_TOKENS`]。
#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CacheOptions {
    pub min_cacheable_tokens: Option<f64>,
}

/// `classifyCache` 的返回值（`cache-diagnostics.ts:68`）。
///
/// 序列化时 `reason` 缺省不出现，键序 `state` → `reason`，与 Node 的对象字面量一致。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CacheVerdict {
    pub state: CacheState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl CacheVerdict {
    fn bare(state: CacheState) -> Self {
        Self {
            state,
            reason: None,
        }
    }

    fn reasoned(state: CacheState, reason: impl Into<String>) -> Self {
        Self {
            state,
            reason: Some(reason.into()),
        }
    }
}

/// 按协议 + 模型挑最小可缓存长度（`cache-diagnostics.ts:31-43`）。
///
/// 纪律同 `MEASURED_1H_HOSTS`：只在能说出依据时偏离缺省，认不出来的模型一律回落
/// 2048 —— 猜一个更小的值会把「本来就不写缓存」误报成失效。
pub fn resolve_min_cacheable_tokens(protocol: ApiFormat, model: &str) -> f64 {
    // OpenAI 系（含兼容网关）官方是 1024 token 起步的自动前缀缓存
    if protocol != ApiFormat::AnthropicMessages {
        return 1_024.0;
    }
    // Node 用 /claude-(opus|sonnet|haiku)-4|claude-4/ 等三条无锚点正则，
    // 在 toLowerCase 之后做子串匹配；这里逐条展开成语义相同的 contains。
    let name = model.to_lowercase();
    if name.contains("claude-opus-4")
        || name.contains("claude-sonnet-4")
        || name.contains("claude-haiku-4")
        || name.contains("claude-4")
    {
        return 1_024.0;
    }
    if name.contains("claude-3-7") || name.contains("claude-3-5") {
        return 2_048.0;
    }
    if name.contains("claude-3-opus") || name.contains("claude-3-sonnet") {
        return 4_096.0;
    }
    CACHE_MIN_INPUT_TOKENS
}

/// 0 命中归因（`cache-diagnostics.ts:65-110`）。
///
/// 判定顺序即 Node 的 return 顺序，不能调换：
/// 命中优先 → 未报告 → 前缀变化 → 首次请求 → 低于缓存粒度 → 空闲超 TTL →
/// 写了没读回 → 协议兜底。
pub fn classify_cache(input: &CacheObservation, options: CacheOptions) -> CacheVerdict {
    // `changedSegments?.length ? ":" + join("+") : ""`：空数组不产生后缀。
    let segment_suffix = input
        .changed_segments
        .as_ref()
        .filter(|segments| !segments.is_empty())
        .map(|segments| format!(":{}", segments.join("+")))
        .unwrap_or_default();

    // 命中优先。前缀变了不等于没命中 —— 老前缀通常还在服务端，只有新增的那一小段是冷写。
    // Node 的条件是 `typeof read === "number" && read > 0`：NaN 是 number 但 `NaN > 0`
    // 为 false，会继续走下面的「0 命中」分支。
    match input.cache_read_tokens {
        Some(read) if read > 0.0 => {
            return if input.prefix_changed && !segment_suffix.is_empty() {
                CacheVerdict::reasoned(CacheState::Warm, format!("prefix_changed{segment_suffix}"))
            } else {
                CacheVerdict::bare(CacheState::Warm)
            };
        }
        // `typeof read !== "number"`：undefined / null 都是「服务商未报告」。
        None => return CacheVerdict::reasoned(CacheState::Unknown, "not_reported"),
        Some(_) => {}
    }

    // 以下都是 0 命中：这时才需要归因「谁把缓存弄没了」
    if input.prefix_changed {
        return CacheVerdict::reasoned(CacheState::Cold, format!("prefix_changed{segment_suffix}"));
    }
    // 首次请求：0 命中是写入缓存的正常结果，不当作异常。
    if !input.had_same_prefix_before {
        return CacheVerdict::reasoned(CacheState::Cold, "first_request");
    }
    let min_cacheable = options
        .min_cacheable_tokens
        .unwrap_or(CACHE_MIN_INPUT_TOKENS);
    if input.input_tokens.unwrap_or(0.0) < min_cacheable {
        return CacheVerdict::reasoned(CacheState::Unknown, "below_cache_granularity");
    }
    // `cacheTtl ? TTL_MS[cacheTtl] : undefined` + `ttlMs !== undefined && idleMs > ttlMs`
    // —— 严格大于：恰好等于 TTL 仍算可读回。
    if let Some(ttl_ms) = input.cache_ttl.map(CacheTtl::millis) {
        if input.idle_ms > ttl_ms {
            return CacheVerdict::reasoned(CacheState::Evicted, "idle_exceeded_ttl");
        }
    }
    // 写了却一次也没读回：前缀字节对、TTL 没过期，说明写进去的条目读不到 ——
    // 典型是网关丢了 cache_control、路由到了不同分片、或请求参数漂移。
    let write = input.cache_write_tokens.unwrap_or(0.0);
    if write > 0.0 {
        return CacheVerdict::reasoned(CacheState::Evicted, "write_no_readback");
    }
    // 没有显式断点的协议只能靠服务端自动缓存：稳定前缀仍报告 0，基本可判定为不支持/未生效。
    if input.protocol != ApiFormat::AnthropicMessages {
        return CacheVerdict::reasoned(CacheState::Unsupported, "stable_prefix_no_cached_tokens");
    }
    // Anthropic 协议下连写都没发生：断点压根没生效（网关剥字段、或整段短于最小可缓存长度）。
    CacheVerdict::reasoned(CacheState::Unsupported, "no_cache_write")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn observation(protocol: ApiFormat, read: Option<f64>) -> CacheObservation {
        CacheObservation {
            protocol,
            cache_ttl: None,
            cache_read_tokens: read,
            cache_write_tokens: None,
            input_tokens: Some(10_000.0),
            prefix_changed: false,
            changed_segments: None,
            had_same_prefix_before: true,
            idle_ms: 1_000.0,
        }
    }

    // JSON 没有 NaN，契约矩阵录不到这些边界；这里按 Node 源码的类型语义钉住。
    #[test]
    fn nan_read_is_a_miss_not_unreported() {
        let mut input = observation(ApiFormat::OpenAiChatCompletions, Some(f64::NAN));
        input.had_same_prefix_before = false;
        assert_eq!(
            classify_cache(&input, CacheOptions::default()),
            CacheVerdict {
                state: CacheState::Cold,
                reason: Some("first_request".into()),
            }
        );
    }

    #[test]
    fn nan_input_tokens_is_not_below_granularity() {
        let mut input = observation(ApiFormat::OpenAiChatCompletions, Some(0.0));
        input.input_tokens = Some(f64::NAN);
        assert_eq!(
            classify_cache(&input, CacheOptions::default()),
            CacheVerdict {
                state: CacheState::Unsupported,
                reason: Some("stable_prefix_no_cached_tokens".into()),
            }
        );
    }

    #[test]
    fn non_positive_write_is_not_a_write() {
        let mut input = observation(ApiFormat::AnthropicMessages, Some(0.0));
        input.cache_write_tokens = Some(-1.0);
        assert_eq!(
            classify_cache(&input, CacheOptions::default()),
            CacheVerdict {
                state: CacheState::Unsupported,
                reason: Some("no_cache_write".into()),
            }
        );
    }
}
