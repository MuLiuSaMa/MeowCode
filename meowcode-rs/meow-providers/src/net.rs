//! 网络层：真正把请求发出去（`reqwest` + rustls）、代理、SSE 分帧与三层超时、失败重试，
//! 以及三个协议的降级判定。
//!
//! 协议层的入站解析与出站请求体已经就位（`chat_completions` / `anthropic_messages` /
//! `responses` / `anthropic_outbound`），这一刀把它们接成
//! 「出站请求体 → 发出去 → 读回帧 → 交给对应的 replay 解析器」。
//!
//! 对齐对象（只读参考）：
//! - `src/agent/http.ts`：`buildAuthHeaders` / `mergeExtraHeaders` / `isRetryableStatus` /
//!   `parseRetryAfter` / `fetchWithRetry`；
//! - `src/agent/proxy.ts`：`normalizeProxyUrl` / `shouldBypassProxy` / `resolveProxyUrl`；
//! - `src/agent/sse.ts`：`readSseFrames`（分帧规则、`[DONE]` 之后 cancel 并 return、三层预算）；
//! - `src/agent/anthropic.ts` 的降级阶梯、`src/agent/responses.ts` 的增量链失效回落。
//!
//! 判定逻辑一律做成**纯函数**（给定状态码 + 失败文本 + 当前状态 → 下一个状态），
//! 这样不用发一个字节就能对着 Node 的分支逐条验。真正需要 socket 的只有
//! [`ReqwestTransport`]，其余都能用 [`Transport`] 的桩实现离线跑。
//!
//! 刻意**没有**用 `eventsource-stream`：它按 WHATWG 规范在空行处派发事件，
//! 而 `readSseFrames` 是**逐 `data:` 行**派发（连续两行 `data:` 不带空行也各算一帧，
//! 流尾没有换行的残行也要算）。两者语义不同，硬套会把帧数对不上，所以这里自己分帧。

use std::collections::BTreeSet;
use std::fmt;
use std::future::pending;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::future::BoxFuture;
use futures_util::{Stream, StreamExt};
use meow_protocol::StreamOutcome;
use meow_store::js::{to_lower_js, trim_js};
use serde_json::Value;

use crate::ReplayError;
use crate::anthropic_outbound::{CacheLevel, DegradeState};

// ---------------------------------------------------------------------------
// 常量
// ---------------------------------------------------------------------------

/// 网关（如 magpie）按 User-Agent 认 agent，用量统计要能认成 MeowCode。
///
/// 版本号跟着 workspace 的 `version` 走；Node 侧 `src/agent/http.ts` 是硬编码的
/// `"MeowCode/1.7.0 (...)"`，发版时两边要一起改。
pub const MEOWCODE_USER_AGENT: &str = concat!(
    "MeowCode/",
    env!("CARGO_PKG_VERSION"),
    " (+https://github.com/MuLiuSaMa/MeowCode)"
);

/// `fetchWithRetry` 的默认值。
pub const DEFAULT_ATTEMPTS: u32 = 3;
pub const DEFAULT_BASE_DELAY_MS: u64 = 600;
pub const DEFAULT_MAX_DELAY_MS: u64 = 30_000;
/// 等待响应头的超时；超时直接失败，不进入重试等待。
pub const DEFAULT_RESPONSE_TIMEOUT_MS: u64 = 45_000;

/// `readSseFrames` 的三层预算。
///
/// - 首帧预算：响应头已到、但第一个**内容**帧还没来的阶段（加密思考 / 长 prefill）。
/// - 流中空闲预算：首个内容帧之后，只用来发现半死连接；收到任何字节（含 keepalive
///   注释）都会续期——推理模型思考阶段可能长时间没有内容增量，但连接仍活着。
/// - 无进展上限：每产出一帧新内容才重置；只抓「一直有帧、但没有新内容、也永远不结束」
///   的滴漏流。
///
/// 空闲预算与 Codex 的默认 stream idle timeout 对齐（300s）：90s 会把 GLM 这类
/// 思考中途停顿超过一分半的上游误判成断流。
pub const DEFAULT_FIRST_TOKEN_TIMEOUT_MS: u64 = 300_000;
pub const DEFAULT_IDLE_TIMEOUT_MS: u64 = 300_000;
pub const DEFAULT_NO_PROGRESS_TIMEOUT_MS: u64 = 600_000;

/// `src/agent/anthropic.ts` 的两个协议头常量（协议层组装请求头时用）。
pub const ANTHROPIC_VERSION: &str = "2023-06-01";
pub const CONTEXT_MANAGEMENT_BETA: &str = "context-management-2025-06-27";

/// 有序的请求头列表。键序与 Node 的对象展开一致（同名覆盖保留原位置，新键追加）。
pub type Headers = Vec<(String, String)>;

// ---------------------------------------------------------------------------
// 错误
// ---------------------------------------------------------------------------

/// 网络层的失败原因，与 Node 端抛出的几类错误一一对应。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NetError {
    /// 传输层失败（连接 / DNS / 读响应体）。
    Transport(String),
    /// 等响应头超时：`ProviderTimeoutError`，不重试。
    ResponseTimeout { timeout_ms: u64 },
    /// SSE 预算内没有新帧：`ProviderTimeoutError`。
    StreamStalled { budget_ms: u64 },
    /// SSE 一直没有新内容：`ProviderTimeoutError`。
    NoProgress { cap_ms: u64 },
    /// 用户主动中止。
    Aborted,
    /// 服务商拒绝：`ProviderRequestError(status, body)`。
    Request { status: u16, body: String },
    /// 响应流本身报错（读完头之后）。
    Replay(ReplayError),
}

/// `Math.round(ms / 1000)`：Node 的报错文案按秒取整。
fn seconds(ms: u64) -> f64 {
    (ms as f64 / 1000.0).round()
}

impl fmt::Display for NetError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Transport(message) => write!(formatter, "{message}"),
            Self::ResponseTimeout { timeout_ms } => write!(
                formatter,
                "Provider did not respond within {}s.",
                seconds(*timeout_ms)
            ),
            Self::StreamStalled { budget_ms } => write!(
                formatter,
                "Model stream stalled for {}s without data.",
                seconds(*budget_ms)
            ),
            Self::NoProgress { cap_ms } => write!(
                formatter,
                "Model stream produced no new output for {}s and was stopped.",
                seconds(*cap_ms)
            ),
            Self::Aborted => write!(formatter, "Aborted"),
            Self::Request { status, body } => write!(
                formatter,
                "Provider request failed ({status}): {}",
                if body.is_empty() {
                    "request failed"
                } else {
                    body
                }
            ),
            Self::Replay(ReplayError::Provider(message)) => write!(formatter, "{message}"),
            // Node 的文案（`provider.ts:479`）：重连事件的 `reason` 逐字节用它。
            Self::Replay(ReplayError::Incomplete) => write!(
                formatter,
                "Model stream ended before completion; the response may be incomplete."
            ),
        }
    }
}

impl std::error::Error for NetError {}

impl From<ReplayError> for NetError {
    fn from(error: ReplayError) -> Self {
        Self::Replay(error)
    }
}

// ---------------------------------------------------------------------------
// 中止
// ---------------------------------------------------------------------------

/// 用户中止信号（对应 Node 的 `AbortSignal`）。
#[derive(Debug, Clone, Default)]
pub struct CancelToken {
    flag: Arc<AtomicBool>,
    notify: Arc<tokio::sync::Notify>,
}

impl CancelToken {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.flag.store(true, Ordering::SeqCst);
        self.notify.notify_waiters();
    }

    pub fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
    }

    /// 取消后立刻返回；`cancel()` 之前一直挂着。
    pub async fn cancelled(&self) {
        loop {
            // 先注册再查标志位：两者之间发生的 cancel 不会丢。
            let notified = self.notify.notified();
            if self.is_cancelled() {
                return;
            }
            notified.await;
        }
    }
}

/// 没有取消信号时用的「永不完成」分支。
async fn never() {
    pending::<()>().await
}

fn is_cancelled(cancel: Option<&CancelToken>) -> bool {
    cancel.is_some_and(CancelToken::is_cancelled)
}

async fn cancelled_or_never(cancel: Option<&CancelToken>) {
    match cancel {
        Some(token) => token.cancelled().await,
        None => never().await,
    }
}

/// 可中止的等待（重试退避用）。
async fn sleep_or_abort(delay_ms: u64, cancel: Option<&CancelToken>) -> Result<(), NetError> {
    tokio::select! {
        biased;
        () = cancelled_or_never(cancel) => Err(NetError::Aborted),
        () = tokio::time::sleep(Duration::from_millis(delay_ms)) => Ok(()),
    }
}

// ---------------------------------------------------------------------------
// 请求头：`buildAuthHeaders` / `mergeExtraHeaders`
// ---------------------------------------------------------------------------

/// 鉴权头风格。缺省按协议传统：Anthropic 系 `x-api-key`，OpenAI 系 `Authorization: Bearer`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthStyle {
    Bearer,
    /// Azure OpenAI（`api-key` 头）。
    ApiKey,
    /// Amazon Bedrock（`Authorization: Bedrock-API-Key <key>`）。
    BedrockApiKey,
    /// 本地推理框架或鉴权完全由 `extraHeaders` 提供。
    None,
}

/// `authStyle` 缺省时的默认形态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthFallback {
    XApiKey,
    Bearer,
}

/// 按 authStyle 生成鉴权头；`apiKey` 为空返回空（服务商原生鉴权）。
pub fn build_auth_headers(
    api_key: Option<&str>,
    style: Option<AuthStyle>,
    fallback: AuthFallback,
) -> Headers {
    let Some(api_key) = api_key.filter(|key| !key.is_empty()) else {
        return Vec::new();
    };
    match style {
        Some(AuthStyle::None) => Vec::new(),
        Some(AuthStyle::ApiKey) => vec![("api-key".to_owned(), api_key.to_owned())],
        Some(AuthStyle::BedrockApiKey) => vec![(
            "authorization".to_owned(),
            format!("Bedrock-API-Key {api_key}"),
        )],
        Some(AuthStyle::Bearer) => vec![("authorization".to_owned(), format!("Bearer {api_key}"))],
        None => match fallback {
            AuthFallback::XApiKey => vec![("x-api-key".to_owned(), api_key.to_owned())],
            AuthFallback::Bearer => {
                vec![("authorization".to_owned(), format!("Bearer {api_key}"))]
            }
        },
    }
}

/// extraHeaders 覆盖在基础头之后：同名以用户配置为准。
///
/// 覆盖是**大小写敏感**的（JS 的对象展开就是精确键匹配），与 Node 一致；
/// 而 `fetchWithRetry` 里 `x-request-id` / `user-agent` 的存在性检查是大小写不敏感的。
pub fn merge_extra_headers(base: &Headers, extra: Option<&Headers>) -> Headers {
    let Some(extra) = extra.filter(|headers| !headers.is_empty()) else {
        return base.clone();
    };
    let mut out = base.clone();
    for (key, value) in extra {
        match out.iter_mut().find(|(existing, _)| existing == key) {
            Some(slot) => slot.1 = value.clone(),
            None => out.push((key.clone(), value.clone())),
        }
    }
    out
}

/// 大小写不敏感地取头。
pub fn header_value<'a>(headers: &'a Headers, name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

/// 每次 HTTP 尝试补上独立的 `x-request-id` 与 `user-agent`（用户显式配置的同名头优先）。
pub fn with_attempt_headers(base: &Headers, request_id: &str) -> Headers {
    let mut out = base.clone();
    if header_value(&out, "x-request-id").is_none() {
        out.push(("x-request-id".to_owned(), request_id.to_owned()));
    }
    if header_value(&out, "user-agent").is_none() {
        out.push(("user-agent".to_owned(), MEOWCODE_USER_AGENT.to_owned()));
    }
    out
}

// ---------------------------------------------------------------------------
// 重试策略：`isRetryableStatus` / `parseRetryAfter` / `fetchWithRetry` 的判定部分
// ---------------------------------------------------------------------------

/// `RETRYABLE_STATUS`：只有这些状态码值得重试。
pub fn is_retryable_status(status: u16) -> bool {
    matches!(status, 408 | 429 | 500 | 502 | 503 | 504 | 529)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryOptions {
    pub attempts: u32,
    pub base_delay_ms: u64,
    pub max_delay_ms: u64,
    /// 等待响应头的超时；超时直接失败，不进入重试等待。
    pub timeout_ms: u64,
}

impl Default for RetryOptions {
    fn default() -> Self {
        Self {
            attempts: DEFAULT_ATTEMPTS,
            base_delay_ms: DEFAULT_BASE_DELAY_MS,
            max_delay_ms: DEFAULT_MAX_DELAY_MS,
            timeout_ms: DEFAULT_RESPONSE_TIMEOUT_MS,
        }
    }
}

impl RetryOptions {
    /// `Math.max(1, options.attempts ?? 3)`：辅助请求传 1 = 失败不重试。
    pub fn with_attempts(mut self, attempts: Option<u32>) -> Self {
        self.attempts = attempts.map_or(DEFAULT_ATTEMPTS, |value| value.max(1));
        self
    }
}

/// `baseDelayMs * 2 ** (attempt - 1)`（饱和，不 panic）。
fn backoff_ms(base_delay_ms: u64, attempt: u32) -> u64 {
    let shift = attempt.saturating_sub(1);
    let factor = if shift >= 64 { u64::MAX } else { 1u64 << shift };
    base_delay_ms.saturating_mul(factor)
}

/// 一次尝试之后的下一步。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryDecision {
    /// 把这次响应交给调用方（状态码不可重试，或已经是最后一次尝试）。
    Respond,
    /// 丢掉响应体，等 `delay_ms` 后再试。
    Retry { delay_ms: u64 },
    /// 最后一次尝试也没拿到响应：抛最后一次的传输错误。
    Fail,
}

/// 拿到响应头之后：`!isRetryableStatus(status) || attempt === attempts` 就直接返回，
/// 否则按 `min(retryAfter ?? 指数退避, maxDelay)` 等待。
pub fn after_response(
    options: &RetryOptions,
    attempt: u32,
    status: u16,
    retry_after_ms: Option<i64>,
) -> RetryDecision {
    if !is_retryable_status(status) || attempt >= options.attempts {
        return RetryDecision::Respond;
    }
    // `??` 只在 null/undefined 时回落：Retry-After 解析出 0 也照用。
    let wanted = match retry_after_ms {
        Some(ms) => ms.max(0) as u64,
        None => backoff_ms(options.base_delay_ms, attempt),
    };
    RetryDecision::Retry {
        delay_ms: wanted.min(options.max_delay_ms),
    }
}

/// 传输层失败（连不上 / DNS / 被重置）：只有指数退避，**不**夹 `maxDelay`——
/// 这是 `fetchWithRetry` 里两条分支的真实差异，别顺手「统一」掉。
pub fn after_transport_error(options: &RetryOptions, attempt: u32) -> RetryDecision {
    if attempt >= options.attempts {
        RetryDecision::Fail
    } else {
        RetryDecision::Retry {
            delay_ms: backoff_ms(options.base_delay_ms, attempt),
        }
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as i64)
}

fn clamp_ms(value: f64) -> i64 {
    if value.is_nan() || value <= 0.0 {
        0
    } else if value >= i64::MAX as f64 {
        i64::MAX
    } else {
        value as i64
    }
}

/// JS 的 `Number(text)`（`StringNumericLiteral` 的子集），失败返回 `None`（= NaN）。
fn js_number(text: &str) -> Option<f64> {
    let trimmed = trim_js(text);
    if trimmed.is_empty() {
        // `Number("")` / `Number("   ")` 都是 0
        return Some(0.0);
    }
    let lower = trimmed.to_ascii_lowercase();
    // 0x / 0b / 0o 不接受符号
    for (prefix, radix) in [("0x", 16u32), ("0b", 2), ("0o", 8)] {
        if let Some(digits) = lower.strip_prefix(prefix) {
            if digits.is_empty() || !digits.chars().all(|c| c.is_digit(radix)) {
                return None;
            }
            return u128::from_str_radix(digits, radix)
                .ok()
                .map(|value| value as f64);
        }
    }
    match lower.as_str() {
        "infinity" | "+infinity" => return Some(f64::INFINITY),
        "-infinity" => return Some(f64::NEG_INFINITY),
        _ => {}
    }

    let bytes = trimmed.as_bytes();
    let mut index = 0;
    if matches!(bytes.first(), Some(b'+' | b'-')) {
        index += 1;
    }
    let int_start = index;
    while index < bytes.len() && bytes[index].is_ascii_digit() {
        index += 1;
    }
    let int_digits = index - int_start;
    let mut frac_digits = 0;
    if index < bytes.len() && bytes[index] == b'.' {
        index += 1;
        let frac_start = index;
        while index < bytes.len() && bytes[index].is_ascii_digit() {
            index += 1;
        }
        frac_digits = index - frac_start;
    }
    if int_digits == 0 && frac_digits == 0 {
        return None;
    }
    if index < bytes.len() && matches!(bytes[index], b'e' | b'E') {
        index += 1;
        if index < bytes.len() && matches!(bytes[index], b'+' | b'-') {
            index += 1;
        }
        let exp_start = index;
        while index < bytes.len() && bytes[index].is_ascii_digit() {
            index += 1;
        }
        if index == exp_start {
            return None;
        }
    }
    if index != bytes.len() {
        return None;
    }
    trimmed.parse::<f64>().ok()
}

const MONTHS: [&str; 12] = [
    "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
];

fn month_from_name(name: &str) -> Option<i64> {
    let lower = name.to_ascii_lowercase();
    MONTHS
        .iter()
        .position(|month| *month == lower)
        .map(|index| index as i64 + 1)
}

fn is_weekday(name: &str) -> bool {
    const DAYS: [&str; 7] = ["sun", "mon", "tue", "wed", "thu", "fri", "sat"];
    let lower = name.to_ascii_lowercase();
    DAYS.iter().any(|day| {
        lower == *day
            || (lower.len() > 3
                && lower.starts_with(day)
                && matches!(&lower[3..], "day" | "sday" | "nesday" | "rsday" | "urday"))
    })
}

/// Howard Hinnant 的 `days_from_civil`：1970-01-01 是 0。
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let day_of_year = (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

fn civil_to_ms(year: i64, month: i64, day: i64, hour: i64, minute: i64, second: i64) -> i64 {
    (days_from_civil(year, month, day) * 86_400 + hour * 3_600 + minute * 60 + second) * 1_000
}

fn parse_clock(text: &str) -> Option<(i64, i64, i64)> {
    let mut parts = text.split(':');
    let hour = parts.next()?.parse::<i64>().ok()?;
    let minute = parts.next()?.parse::<i64>().ok()?;
    let second = parts.next()?.parse::<i64>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    if !(0..=23).contains(&hour) || !(0..=59).contains(&minute) || !(0..=60).contains(&second) {
        return None;
    }
    Some((hour, minute, second))
}

/// 时区偏移（分钟）：V8 认的那几个缩写，外加 `+HHMM` / `-HHMM` / `+HH:MM`。
fn zone_offset_minutes(zone: &str) -> Option<i64> {
    let upper = zone.to_ascii_uppercase();
    match upper.as_str() {
        "UT" | "GMT" | "UTC" | "Z" => Some(0),
        "EST" => Some(-300),
        "EDT" => Some(-240),
        "CST" => Some(-360),
        "CDT" => Some(-300),
        "MST" => Some(-420),
        "MDT" => Some(-360),
        "PST" => Some(-480),
        "PDT" => Some(-420),
        _ => {
            let (sign, rest) = match upper.as_bytes().first()? {
                b'+' => (1i64, &upper[1..]),
                b'-' => (-1i64, &upper[1..]),
                _ => return None,
            };
            let digits: String = rest.chars().filter(|c| *c != ':').collect();
            if digits.len() != 4 || !digits.chars().all(|c| c.is_ascii_digit()) {
                return None;
            }
            let hours: i64 = digits[..2].parse().ok()?;
            let minutes: i64 = digits[2..].parse().ok()?;
            Some(sign * (hours * 60 + minutes))
        }
    }
}

fn zoned_to_ms(
    year: i64,
    month: i64,
    day: i64,
    hour: i64,
    minute: i64,
    second: i64,
    zone: &str,
) -> Option<i64> {
    let offset = zone_offset_minutes(zone)?;
    Some(civil_to_ms(year, month, day, hour, minute, second) - offset * 60_000)
}

/// `Sun, 06 Nov 1994 08:49:37 GMT`（IMF-fixdate，Retry-After 唯一不废弃的写法）。
fn parse_imf_fixdate(text: &str) -> Option<i64> {
    let (day_name, rest) = text.split_once(", ")?;
    if !is_weekday(day_name) {
        return None;
    }
    let mut parts = rest.split(' ');
    let day = parts.next()?.parse::<i64>().ok()?;
    let month = month_from_name(parts.next()?)?;
    let year = parts.next()?.parse::<i64>().ok()?;
    let (hour, minute, second) = parse_clock(parts.next()?)?;
    let zone = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    zoned_to_ms(year, month, day, hour, minute, second, zone)
}

/// `Sunday, 06-Nov-94 08:49:37 GMT`（RFC 850，两位年份按 JS 的规则展开）。
fn parse_rfc850(text: &str) -> Option<i64> {
    let (day_name, rest) = text.split_once(", ")?;
    if !is_weekday(day_name) {
        return None;
    }
    let mut parts = rest.split(' ');
    let mut date = parts.next()?.split('-');
    let day = date.next()?.parse::<i64>().ok()?;
    let month = month_from_name(date.next()?)?;
    let short_year = date.next()?.parse::<i64>().ok()?;
    if date.next().is_some() {
        return None;
    }
    let year = if short_year < 50 {
        2000 + short_year
    } else {
        1900 + short_year
    };
    let (hour, minute, second) = parse_clock(parts.next()?)?;
    let zone = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    zoned_to_ms(year, month, day, hour, minute, second, zone)
}

/// `Sun Nov  6 08:49:37 1994`（asctime）。
///
/// 与 V8 的差异：V8 把没有时区的 asctime 当**本地时间**，这里当 UTC
/// （标准库里拿不到本地偏移）。asctime 本来就是废弃写法，且 `Retry-After`
/// 会把差值夹到 ≥ 0，所以只影响「正好在当下附近」的那种边界。
fn parse_asctime(text: &str) -> Option<i64> {
    let mut parts = text.split_whitespace();
    if !is_weekday(parts.next()?) {
        return None;
    }
    let month = month_from_name(parts.next()?)?;
    let day = parts.next()?.parse::<i64>().ok()?;
    let (hour, minute, second) = parse_clock(parts.next()?)?;
    let year = parts.next()?.parse::<i64>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some(civil_to_ms(year, month, day, hour, minute, second))
}

/// `Date.parse` 里 Retry-After 会用到的那部分：HTTP-date 的三种写法。
fn parse_http_date(text: &str) -> Option<i64> {
    let trimmed = trim_js(text);
    parse_imf_fixdate(trimmed)
        .or_else(|| parse_rfc850(trimmed))
        .or_else(|| parse_asctime(trimmed))
}

/// 解析 `Retry-After`（秒数或 HTTP 日期），返回毫秒；`now_ms` 让日期分支可离线验。
pub fn parse_retry_after(value: Option<&str>, now_ms: i64) -> Option<i64> {
    let value = value?;
    // `if (!value) return undefined`：空串直接没有
    if value.is_empty() {
        return None;
    }
    if let Some(seconds) = js_number(value) {
        // `Number.isFinite`：Infinity 与 NaN 都往下走日期分支
        if seconds.is_finite() {
            return Some(clamp_ms(seconds * 1000.0));
        }
    }
    let date = parse_http_date(value)?;
    Some((date - now_ms).max(0))
}

// ---------------------------------------------------------------------------
// 代理：`src/agent/proxy.ts`
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ProxyMode {
    #[default]
    Direct,
    System,
    Manual,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ProxyConfig {
    pub mode: ProxyMode,
    /// manual 模式下必填；其他模式忽略。
    pub url: String,
}

struct ParsedUrl {
    /// `http:` / `https:`（带冒号，和 `URL.protocol` 一致）。
    protocol: String,
    /// IPv6 字面量保留方括号（`URL.hostname` 就是这样）。
    hostname: String,
    port: Option<u16>,
    pathname: String,
}

impl ParsedUrl {
    /// `URL.host`：默认端口被抹掉。
    fn host(&self) -> String {
        let default_port = if self.protocol == "https:" { 443 } else { 80 };
        match self.port {
            Some(port) if port != default_port => format!("{}:{port}", self.hostname),
            _ => self.hostname.clone(),
        }
    }
}

fn has_scheme(text: &str) -> bool {
    let Some((scheme, _)) = text.split_once("://") else {
        return false;
    };
    let mut chars = scheme.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-'))
}

fn split_host_port(host: &str) -> Option<(&str, Option<u16>)> {
    if let Some(rest) = host.strip_prefix('[') {
        let (inside, after) = rest.split_once(']')?;
        let port = match after.strip_prefix(':') {
            None | Some("") => None,
            Some(digits) => Some(digits.parse::<u16>().ok()?),
        };
        return Some((&host[..inside.len() + 2], port));
    }
    match host.rsplit_once(':') {
        Some((name, "")) => Some((name, None)),
        Some((name, digits)) => Some((name, Some(digits.parse::<u16>().ok()?))),
        None => Some((host, None)),
    }
}

fn hostname_is_valid(hostname: &str) -> bool {
    !hostname.chars().any(|c| {
        c.is_whitespace()
            || c.is_control()
            || matches!(c, '"' | '<' | '>' | '\\' | '^' | '|' | '{' | '}' | '`')
    })
}

/// 只认 http/https 的最小 `new URL()`：够 `normalizeProxyUrl` / `shouldBypassProxy` 用。
fn parse_http_url(url: &str) -> Option<ParsedUrl> {
    let (scheme, rest) = url.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return None;
    }
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let after = &rest[authority_end..];
    let path_end = after.find(['?', '#']).unwrap_or(after.len());
    let host_part = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    let (hostname, port) = split_host_port(host_part)?;
    if hostname.is_empty() || !hostname_is_valid(hostname) {
        return None;
    }
    Some(ParsedUrl {
        protocol: format!("{scheme}:"),
        hostname: hostname.to_ascii_lowercase(),
        port,
        pathname: after[..path_end].to_owned(),
    })
}

/// 规范化代理地址：补 `http://` 前缀、去尾部斜杠、校验协议。非法地址返回 `None`。
pub fn normalize_proxy_url(raw: &str) -> Option<String> {
    let trimmed = trim_js(raw);
    if trimmed.is_empty() {
        return None;
    }
    let with_scheme = if has_scheme(trimmed) {
        trimmed.to_owned()
    } else {
        format!("http://{trimmed}")
    };
    let parsed = parse_http_url(&with_scheme)?;
    let pathname = parsed
        .pathname
        .strip_suffix('/')
        .unwrap_or(&parsed.pathname);
    Some(format!("{}//{}{pathname}", parsed.protocol, parsed.host()))
}

/// NO_PROXY 匹配：支持 `*`、裸域名、前导点、`host:port`。
pub fn should_bypass_proxy(target: &str, no_proxy: &str) -> bool {
    let entries: Vec<String> = no_proxy
        .split(',')
        .map(|entry| trim_js(entry).to_lowercase())
        .filter(|entry| !entry.is_empty())
        .collect();
    if entries.is_empty() {
        return false;
    }
    // `new URL(target)` 抛错 → 不绕过
    let Some(parsed) = parse_http_url(target) else {
        return false;
    };
    let host = parsed.hostname;
    for entry in &entries {
        if entry == "*" {
            return true;
        }
        // `entry.replace(/^\./, "").replace(/:\d+$/, "")`
        let bare = entry.strip_prefix('.').unwrap_or(entry);
        let bare = bare
            .rsplit_once(':')
            .filter(|(_, port)| !port.is_empty() && port.chars().all(|c| c.is_ascii_digit()))
            .map_or(bare, |(name, _)| name);
        if bare.is_empty() {
            continue;
        }
        if host == bare || host.ends_with(&format!(".{bare}")) {
            return true;
        }
    }
    false
}

/// 当前配置下应该使用的代理地址；不需要代理时返回 `None`。
///
/// `env` 按名字读环境变量（`MEOWCODE_PROXY_URL` / `HTTPS_PROXY` / … / `NO_PROXY`），
/// 传闭包进来是为了离线单测。
pub fn resolve_proxy_url(
    config: &ProxyConfig,
    env: &dyn Fn(&str) -> Option<String>,
    target: Option<&str>,
) -> Option<String> {
    match config.mode {
        ProxyMode::Direct => None,
        ProxyMode::Manual => normalize_proxy_url(&config.url),
        ProxyMode::System => {
            let system_url = [
                "MEOWCODE_PROXY_URL",
                "HTTPS_PROXY",
                "https_proxy",
                "HTTP_PROXY",
                "http_proxy",
                "ALL_PROXY",
                "all_proxy",
            ]
            .iter()
            .find_map(|name| normalize_proxy_url(env(name).as_deref().unwrap_or("")))?;
            if let Some(target) = target {
                let no_proxy = env("NO_PROXY")
                    .or_else(|| env("no_proxy"))
                    .unwrap_or_default();
                if should_bypass_proxy(target, &no_proxy) {
                    return None;
                }
            }
            Some(system_url)
        }
    }
}

// ---------------------------------------------------------------------------
// SSE 分帧
// ---------------------------------------------------------------------------

/// 一行 SSE 文本 → 这一帧的 `data`。不是 `data:` 行返回 `None`。
///
/// `line.trim()` 之后以 `data:` 开头才要，再 `slice(5).trim()`。
pub fn frame_data(line: &str) -> Option<&str> {
    let trimmed = trim_js(line);
    if !trimmed.starts_with("data:") {
        return None;
    }
    Some(trim_js(&trimmed["data:".len()..]))
}

/// OpenAI 兼容流以 `[DONE]` 结束；`readSseFrames` 收到它就 cancel 并 return。
pub fn is_done_frame(data: &str) -> bool {
    data == "[DONE]"
}

/// 增量行切分：按 `/\r?\n/` 切（只认 `\n` 结尾，前面紧跟的 `\r` 归行去掉）。
///
/// 按字节切再逐行解码：换行符不可能落在多字节 UTF-8 序列中间，
/// 所以分块把多字节字符切开也拿得到同样的结果（等价于 Node 的 `TextDecoder({stream:true})`）。
#[derive(Debug, Default)]
pub struct LineSplitter {
    pending: Vec<u8>,
}

impl LineSplitter {
    /// 喂一个网络 chunk，返回这次新完成的行（不含行终止符）。
    pub fn push(&mut self, chunk: &[u8]) -> Vec<String> {
        self.pending.extend_from_slice(chunk);
        let mut lines = Vec::new();
        let mut start = 0;
        while let Some(offset) = self.pending[start..].iter().position(|byte| *byte == b'\n') {
            let end = start + offset;
            let line_end = if end > start && self.pending[end - 1] == b'\r' {
                end - 1
            } else {
                end
            };
            lines.push(String::from_utf8_lossy(&self.pending[start..line_end]).into_owned());
            start = end + 1;
        }
        if start > 0 {
            self.pending.drain(..start);
        }
        lines
    }

    /// 流结束时还没换行的残行（Node 的 `buffer`）。
    pub fn take_tail(&mut self) -> Option<String> {
        if self.pending.is_empty() {
            return None;
        }
        let tail = String::from_utf8_lossy(&self.pending).into_owned();
        self.pending.clear();
        Some(tail)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SseOptions {
    /// 首帧预算：响应头已到、但第一个**内容**帧还没来。
    pub first_token_timeout_ms: u64,
    /// 流中空闲预算：首个内容帧之后。
    pub idle_timeout_ms: u64,
    /// 无进展上限；0 = 关掉这一层。
    pub no_progress_timeout_ms: u64,
}

impl Default for SseOptions {
    fn default() -> Self {
        Self {
            first_token_timeout_ms: DEFAULT_FIRST_TOKEN_TIMEOUT_MS,
            idle_timeout_ms: DEFAULT_IDLE_TIMEOUT_MS,
            no_progress_timeout_ms: DEFAULT_NO_PROGRESS_TIMEOUT_MS,
        }
    }
}

impl SseOptions {
    /// `Number.isFinite(x) && x > 0 ? min(floor(x), 2147483647) : 0`
    fn progress_cap_ms(&self) -> u64 {
        if self.no_progress_timeout_ms == 0 {
            0
        } else {
            self.no_progress_timeout_ms.min(2_147_483_647)
        }
    }
}

/// `readSseFrames` 的产物。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SseRead {
    /// 每个网络 chunk 的原始字节（与 Node 录制用的 `onChunk` 同形），交给 replay 解析器。
    pub chunks: Vec<Vec<u8>>,
    /// 是否收到了 `[DONE]`（收到就 cancel，后面的字节不再读）。
    pub saw_done: bool,
}

/// 读 SSE 帧：分帧、三个预算、`[DONE]` 之后 cancel 并 return。
///
/// `on_frame(data)` 返回 `true` 表示这一帧产出了新内容（文本 / 思考 / 工具参数增量），
/// 只有它能把首帧预算切到空闲预算、也只有它能续无进展上限——metadata / usage / ping 不算。
/// 各协议自己提供这个判据（Node 侧是各自的 streamer），这里不猜。
pub async fn read_sse_frames<S>(
    body: S,
    on_frame: &mut dyn FnMut(&str) -> bool,
    options: &SseOptions,
    cancel: Option<&CancelToken>,
) -> Result<SseRead, NetError>
where
    S: Stream<Item = Result<Vec<u8>, TransportError>> + Unpin,
{
    let mut body = body;
    let mut splitter = LineSplitter::default();
    let mut chunks: Vec<Vec<u8>> = Vec::new();
    let mut budget_ms = options.first_token_timeout_ms;
    let mut content_started = false;
    let mut data_deadline = tokio::time::Instant::now() + Duration::from_millis(budget_ms);
    let progress_cap = options.progress_cap_ms();
    let mut progress_deadline = (progress_cap > 0)
        .then(|| tokio::time::Instant::now() + Duration::from_millis(progress_cap));

    loop {
        if is_cancelled(cancel) {
            return Err(NetError::Aborted);
        }
        let next_deadline = match progress_deadline {
            Some(deadline) if deadline < data_deadline => deadline,
            _ => data_deadline,
        };
        let item = tokio::select! {
            biased;
            () = cancelled_or_never(cancel) => return Err(NetError::Aborted),
            () = tokio::time::sleep_until(next_deadline) => {
                // 两个预算同时到期时，无进展优先（与 Node 抛错的顺序一致）
                if progress_deadline.is_some_and(|deadline| tokio::time::Instant::now() >= deadline) {
                    return Err(NetError::NoProgress { cap_ms: progress_cap });
                }
                return Err(NetError::StreamStalled { budget_ms });
            }
            item = body.next() => item,
        };
        let Some(item) = item else { break };
        let bytes = item.map_err(|error| NetError::Transport(error.to_string()))?;
        chunks.push(bytes.clone());
        // 首个内容帧之后，任何字节都证明连接还活着（keepalive 注释、半行帧都算）；
        // 首帧阶段仍只认 data 帧，避免 bookkeeping 把首帧预算无限拖长。
        if content_started {
            data_deadline =
                tokio::time::Instant::now() + Duration::from_millis(options.idle_timeout_ms);
        }
        for line in splitter.push(&bytes) {
            let Some(data) = frame_data(&line) else {
                continue;
            };
            if on_frame(data) {
                content_started = true;
                budget_ms = options.idle_timeout_ms;
                if progress_cap > 0 {
                    progress_deadline =
                        Some(tokio::time::Instant::now() + Duration::from_millis(progress_cap));
                }
            }
            // 真正的 data: 帧同样续期（首帧阶段唯一的续期来源）
            data_deadline = tokio::time::Instant::now() + Duration::from_millis(budget_ms);
            if is_done_frame(data) {
                // 有些网关不主动关连接，不能等它超时
                return Ok(SseRead {
                    chunks,
                    saw_done: true,
                });
            }
        }
    }

    if let Some(tail) = splitter.take_tail() {
        if let Some(data) = frame_data(&tail) {
            let _ = on_frame(data);
            if is_done_frame(data) {
                return Ok(SseRead {
                    chunks,
                    saw_done: true,
                });
            }
        }
    }
    Ok(SseRead {
        chunks,
        saw_done: false,
    })
}

// ---------------------------------------------------------------------------
// 传输抽象
// ---------------------------------------------------------------------------

/// 响应体的字节流。每个 item 是一个网络 chunk（边界与 Node 录制一致）。
pub type ByteStream = Pin<Box<dyn Stream<Item = Result<Vec<u8>, TransportError>> + Send>>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpRequest {
    pub method: String,
    pub url: String,
    pub headers: Headers,
    pub body: Vec<u8>,
}

pub struct HttpResponse {
    pub status: u16,
    pub headers: Headers,
    pub body: ByteStream,
}

impl fmt::Debug for HttpResponse {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("HttpResponse")
            .field("status", &self.status)
            .field("headers", &self.headers)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransportError {
    /// 连接 / DNS / TLS / 写请求失败。
    Connect(String),
    /// 读响应体失败。
    Body(String),
}

impl fmt::Display for TransportError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Connect(message) | Self::Body(message) => write!(formatter, "{message}"),
        }
    }
}

/// 发送层抽象：真实现是 [`ReqwestTransport`]，测试里换成桩就能离线跑。
pub trait Transport: Send + Sync {
    fn send<'a>(
        &'a self,
        request: HttpRequest,
    ) -> BoxFuture<'a, Result<HttpResponse, TransportError>>;
}

/// `reqwest`（rustls）实现。
pub struct ReqwestTransport {
    client: reqwest::Client,
}

impl ReqwestTransport {
    /// `proxy_url` 为 `None` = 直连。
    ///
    /// 显式 `no_proxy()`：`direct` 模式必须真的直连，不能让 reqwest 去读 `HTTPS_PROXY` 或系统代理
    /// （Node 侧 `applyProxy` 在 direct 模式下也是原样返回 init）。
    pub fn new(proxy_url: Option<&str>) -> Result<Self, NetError> {
        let mut builder = reqwest::Client::builder().no_proxy();
        if let Some(url) = proxy_url {
            let proxy = reqwest::Proxy::all(url)
                .map_err(|error| NetError::Transport(format!("invalid proxy url: {error}")))?;
            builder = builder.proxy(proxy);
        }
        let client = builder
            .build()
            .map_err(|error| NetError::Transport(error.to_string()))?;
        Ok(Self { client })
    }

    /// 不跟随重定向的客户端：`web_fetch` 要自己看到 3xx 并决定怎么处理（Node 的
    /// `redirect: "manual"`），reqwest 默认会跟 10 跳。
    pub fn without_redirects(proxy_url: Option<&str>) -> Result<Self, NetError> {
        let mut builder = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none());
        if let Some(url) = proxy_url {
            let proxy = reqwest::Proxy::all(url)
                .map_err(|error| NetError::Transport(format!("invalid proxy url: {error}")))?;
            builder = builder.proxy(proxy);
        }
        let client = builder
            .build()
            .map_err(|error| NetError::Transport(error.to_string()))?;
        Ok(Self { client })
    }

    pub fn from_client(client: reqwest::Client) -> Self {
        Self { client }
    }
}

impl Transport for ReqwestTransport {
    fn send<'a>(
        &'a self,
        request: HttpRequest,
    ) -> BoxFuture<'a, Result<HttpResponse, TransportError>> {
        Box::pin(async move {
            let method = reqwest::Method::from_bytes(request.method.as_bytes())
                .unwrap_or(reqwest::Method::POST);
            let mut builder = self.client.request(method, &request.url);
            for (name, value) in &request.headers {
                builder = builder.header(name.as_str(), value.as_str());
            }
            if !request.body.is_empty() {
                builder = builder.body(request.body);
            }
            let response = builder
                .send()
                .await
                .map_err(|error| TransportError::Connect(error.to_string()))?;
            let status = response.status().as_u16();
            let headers = response
                .headers()
                .iter()
                .map(|(name, value)| {
                    (
                        name.as_str().to_owned(),
                        value.to_str().unwrap_or_default().to_owned(),
                    )
                })
                .collect();
            let body: ByteStream = Box::pin(response.bytes_stream().map(|chunk| {
                chunk
                    .map(|bytes| bytes.to_vec())
                    .map_err(|error| TransportError::Body(error.to_string()))
            }));
            Ok(HttpResponse {
                status,
                headers,
                body,
            })
        })
    }
}

// ---------------------------------------------------------------------------
// 协议分派与发送循环
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Protocol {
    ChatCompletions,
    AnthropicMessages,
    OpenAiResponses,
}

impl Protocol {
    /// `provider.protocol`；缺省是 `openai-chat-completions`。
    pub fn parse(name: Option<&str>) -> Self {
        match name {
            Some("anthropic-messages") => Self::AnthropicMessages,
            Some("openai-responses") => Self::OpenAiResponses,
            _ => Self::ChatCompletions,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::ChatCompletions => "openai-chat-completions",
            Self::AnthropicMessages => "anthropic-messages",
            Self::OpenAiResponses => "openai-responses",
        }
    }
}

/// 把读回来的分块交给对应协议的 replay 解析器。
pub fn replay_for(
    protocol: Protocol,
    chunks: &[Vec<u8>],
    incremental_active: bool,
) -> Result<StreamOutcome, ReplayError> {
    match protocol {
        Protocol::ChatCompletions => crate::chat_completions::replay(chunks),
        Protocol::AnthropicMessages => crate::anthropic_messages::replay(chunks),
        Protocol::OpenAiResponses => crate::responses::replay(chunks, incremental_active),
    }
}

/// 出站请求：协议层产出的请求体 + URL + 头。
#[derive(Debug, Clone)]
pub struct StreamRequest {
    pub url: String,
    pub headers: Headers,
    pub body: Value,
}

impl StreamRequest {
    pub fn post(url: impl Into<String>, headers: Headers, body: Value) -> Self {
        Self {
            url: url.into(),
            headers,
            body,
        }
    }

    /// `body: JSON.stringify(request)`：`preserve_order` 保证键序与 Node 一致。
    pub fn to_http(&self) -> HttpRequest {
        HttpRequest {
            method: "POST".to_owned(),
            url: self.url.clone(),
            headers: self.headers.clone(),
            body: serde_json::to_vec(&self.body).unwrap_or_default(),
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct SendOptions<'a> {
    pub retry: RetryOptions,
    pub sse: SseOptions,
    pub cancel: Option<&'a CancelToken>,
}

/// 发送客户端：传输 + 每次尝试的请求 id 生成器。
#[derive(Clone)]
pub struct Client {
    transport: Arc<dyn Transport>,
    new_request_id: Arc<dyn Fn() -> String + Send + Sync>,
}

impl Client {
    pub fn new(transport: Arc<dyn Transport>) -> Self {
        Self::with_request_ids(transport, Arc::new(|| uuid::Uuid::new_v4().to_string()))
    }

    /// 注入请求 id 生成器（测试用：可以断言「每次尝试一个独立 id」）。
    pub fn with_request_ids(
        transport: Arc<dyn Transport>,
        new_request_id: Arc<dyn Fn() -> String + Send + Sync>,
    ) -> Self {
        Self {
            transport,
            new_request_id,
        }
    }

    /// 共享重试层：只用于拿到响应头之前的失败；流式响应一旦开始就不再重试。
    pub async fn fetch_with_retry(
        &self,
        request: &HttpRequest,
        options: &RetryOptions,
        cancel: Option<&CancelToken>,
    ) -> Result<HttpResponse, NetError> {
        for attempt in 1..=options.attempts.max(1) {
            if is_cancelled(cancel) {
                return Err(NetError::Aborted);
            }
            // 每次 HTTP 尝试一个独立请求 id：代理/网关的日志与错误回执能对上具体那一次。
            let attempt_request = HttpRequest {
                method: request.method.clone(),
                url: request.url.clone(),
                headers: with_attempt_headers(&request.headers, &(self.new_request_id)()),
                body: request.body.clone(),
            };
            let sent = tokio::select! {
                biased;
                () = cancelled_or_never(cancel) => return Err(NetError::Aborted),
                result = tokio::time::timeout(
                    Duration::from_millis(options.timeout_ms),
                    self.transport.send(attempt_request),
                ) => result,
            };
            let response = match sent {
                // 超时直接失败，不进入重试等待
                Err(_elapsed) => {
                    return Err(NetError::ResponseTimeout {
                        timeout_ms: options.timeout_ms,
                    });
                }
                Ok(Err(error)) => {
                    if is_cancelled(cancel) {
                        return Err(NetError::Aborted);
                    }
                    match after_transport_error(options, attempt) {
                        RetryDecision::Retry { delay_ms } => {
                            sleep_or_abort(delay_ms, cancel).await?;
                            continue;
                        }
                        _ => return Err(NetError::Transport(error.to_string())),
                    }
                }
                Ok(Ok(response)) => response,
            };
            let retry_after =
                parse_retry_after(header_value(&response.headers, "retry-after"), now_ms());
            match after_response(options, attempt, response.status, retry_after) {
                RetryDecision::Retry { delay_ms } => {
                    // `response.body?.cancel()`：丢掉响应体，别让连接半开着
                    drop(response);
                    sleep_or_abort(delay_ms, cancel).await?;
                }
                _ => return Ok(response),
            }
        }
        Err(NetError::Transport(
            "Request failed after retries".to_owned(),
        ))
    }

    /// 「出站请求体 → 发出去 → 读回帧 → 交给对应 replay 解析器」。
    ///
    /// 不含降级阶梯：anthropic 的缓存 / thinking 降级与 responses 的全量回落由调用方用
    /// [`anthropic_degrade_step`] / [`responses_should_resend_full`] 判定后重调本方法，
    /// 判定本身是纯函数，可以离线验。
    pub async fn stream_model(
        &self,
        request: &StreamRequest,
        protocol: Protocol,
        incremental_active: bool,
        options: &SendOptions<'_>,
        on_frame: &mut dyn FnMut(&str) -> bool,
    ) -> Result<StreamOutcome, NetError> {
        let response = self
            .fetch_with_retry(&request.to_http(), &options.retry, options.cancel)
            .await?;
        if !(200..300).contains(&response.status) {
            let body = collect_text(response.body).await;
            return Err(NetError::Request {
                status: response.status,
                body,
            });
        }
        let read = read_sse_frames(response.body, on_frame, &options.sse, options.cancel).await?;
        replay_for(protocol, &read.chunks, incremental_active).map_err(NetError::Replay)
    }
}

/// `await response.text()`：整段读出来按 UTF-8 解码。
async fn collect_text(mut body: ByteStream) -> String {
    let mut bytes = Vec::new();
    while let Some(item) = body.next().await {
        if let Ok(chunk) = item {
            bytes.extend_from_slice(&chunk);
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

// ---------------------------------------------------------------------------
// 降级判定（纯函数）
// ---------------------------------------------------------------------------

/// JS 正则的 `.` 不匹配行终止符。
fn is_line_terminator(c: char) -> bool {
    matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}')
}

/// `head.*tail`：两个词必须在同一行。
fn contains_on_one_line(haystack: &str, head: &str, tail: &str) -> bool {
    let mut from = 0;
    while let Some(offset) = haystack[from..].find(head) {
        let start = from + offset + head.len();
        let line_end = haystack[start..]
            .find(is_line_terminator)
            .map_or(haystack.len(), |index| start + index);
        if haystack[start..line_end].contains(tail) {
            return true;
        }
        from = start;
    }
    false
}

/// `prompt.?cach`：`.?` 是 0 或 1 个非行终止符。
fn matches_prompt_cach(haystack: &str) -> bool {
    const HEAD: &str = "prompt";
    const TAIL: &str = "cach";
    let mut from = 0;
    while let Some(offset) = haystack[from..].find(HEAD) {
        let after = from + offset + HEAD.len();
        if haystack[after..].starts_with(TAIL) {
            return true;
        }
        if let Some(next) = haystack[after..].chars().next() {
            if !is_line_terminator(next) && haystack[after + next.len_utf8()..].starts_with(TAIL) {
                return true;
            }
        }
        from = after;
    }
    false
}

/// `/cache_control|prompt.?cach|unknown.*cache|invalid.*cache/i`
pub fn looks_like_cache_rejection(failure_text: &str) -> bool {
    let text = to_lower_js(failure_text);
    text.contains("cache_control")
        || matches_prompt_cach(&text)
        || contains_on_one_line(&text, "unknown", "cache")
        || contains_on_one_line(&text, "invalid", "cache")
}

/// `/context[-_]management|clear_tool_uses|context editing/i`
pub fn looks_like_context_editing_rejection(failure_text: &str) -> bool {
    let text = to_lower_js(failure_text);
    text.contains("context-management")
        || text.contains("context_management")
        || text.contains("clear_tool_uses")
        || text.contains("context editing")
}

/// `/thinking|budget_tokens/i`
pub fn looks_like_thinking_rejection(failure_text: &str) -> bool {
    let text = to_lower_js(failure_text);
    text.contains("thinking") || text.contains("budget_tokens")
}

/// `/signature|redacted_thinking|thinking.*block|block.*thinking/i`
pub fn looks_like_signature_rejection(failure_text: &str) -> bool {
    let text = to_lower_js(failure_text);
    text.contains("signature")
        || text.contains("redacted_thinking")
        || contains_on_one_line(&text, "thinking", "block")
        || contains_on_one_line(&text, "block", "thinking")
}

/// 降级记忆（Node 侧是模块级的几个 Set，按 provider id 记）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DegradeMemory {
    /// 连 `cache_control` 字段都不认。
    pub cache_control_unsupported: BTreeSet<String>,
    /// 网关嫌断点多：只留 2 个断点。
    pub gateway_minimal: BTreeSet<String>,
    pub context_editing_unsupported: BTreeSet<String>,
    pub thinking_unsupported: BTreeSet<String>,
    /// 端点认 thinking 但拒绝回放历史签名块（跨模型签名不可移植）。
    pub history_thinking_rejected: BTreeSet<String>,
}

/// 一次降级要记进记忆的条目。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DegradeNote {
    GatewayMinimalCache,
    CacheControlUnsupported,
    ContextEditingUnsupported,
    ThinkingUnsupported,
    HistoryThinkingRejected,
}

impl DegradeMemory {
    pub fn note(&mut self, provider_key: &str, note: DegradeNote) {
        let key = provider_key.to_owned();
        match note {
            DegradeNote::GatewayMinimalCache => {
                self.gateway_minimal.insert(key);
            }
            DegradeNote::CacheControlUnsupported => {
                self.cache_control_unsupported.insert(key);
            }
            DegradeNote::ContextEditingUnsupported => {
                self.context_editing_unsupported.insert(key);
            }
            DegradeNote::ThinkingUnsupported => {
                self.thinking_unsupported.insert(key);
            }
            DegradeNote::HistoryThinkingRejected => {
                self.history_thinking_rejected.insert(key);
            }
        }
    }

    /// 降级记忆先查：曾 400 过的 provider 直接按降级态起步，不再每轮试错。
    ///
    /// `base` 是降级记忆全空时的初始态（`DegradeState::initial`）。
    pub fn anthropic_initial_state(&self, provider_key: &str, base: DegradeState) -> DegradeState {
        DegradeState {
            cache_level: if self.cache_control_unsupported.contains(provider_key) {
                CacheLevel::Off
            } else if self.gateway_minimal.contains(provider_key) {
                CacheLevel::Minimal
            } else {
                base.cache_level
            },
            use_thinking: base.use_thinking && !self.thinking_unsupported.contains(provider_key),
            history_thinking_stripped: self.history_thinking_rejected.contains(provider_key),
            context_editing_on: base.context_editing_on
                && !self.context_editing_unsupported.contains(provider_key),
        }
    }
}

/// 三个判定阶段的进度：缓存阶梯（可循环）跑完之后才轮到 context editing，再之后才是 thinking。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnthropicPhase {
    CacheLadder,
    ContextEditing,
    Thinking,
    Done,
}

/// 发送循环里的持久状态（Node 的 `cacheLevel` / `useThinking` / `contextEditingOn`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AnthropicDegradeState {
    pub cache_level: CacheLevel,
    /// Node 的 `useThinking`：本次请求是否带 thinking 参数与历史思考块。
    pub use_thinking: bool,
    pub history_thinking_stripped: bool,
    pub context_editing_on: bool,
    pub phase: AnthropicPhase,
}

impl AnthropicDegradeState {
    /// 降级记忆全空时的起步状态。
    pub fn initial(state: DegradeState) -> Self {
        Self {
            cache_level: state.cache_level,
            use_thinking: state.use_thinking,
            history_thinking_stripped: state.history_thinking_stripped,
            context_editing_on: state.context_editing_on,
            phase: AnthropicPhase::CacheLadder,
        }
    }

    /// `send(level, withThinking)`：协议层实际吃的是 `DegradeState`。
    pub fn request_state(&self, with_thinking: bool) -> DegradeState {
        DegradeState {
            cache_level: self.cache_level,
            use_thinking: with_thinking,
            history_thinking_stripped: self.history_thinking_stripped,
            context_editing_on: self.context_editing_on,
        }
    }
}

/// 一次重发。
///
/// `PartialEq` 手写：`request_state` 是别人维护的 `DegradeState`（只有 `Debug + Clone + Copy`），
/// 不能在那边加派生，只能在这里逐字段比。
#[derive(Debug, Clone, Copy)]
pub struct AnthropicResend {
    /// `send(level, withThinking)` 的第二个参数。
    pub with_thinking: bool,
    /// 协议层构建这一具请求体要用的状态。
    pub request_state: DegradeState,
    /// 下一轮判定用的状态。
    pub next: AnthropicDegradeState,
    /// 这次降级要记进降级记忆的条目。
    pub note: DegradeNote,
}

/// 两个 `DegradeState` 是否逐字段相同。
pub fn same_degrade_state(a: DegradeState, b: DegradeState) -> bool {
    a.cache_level == b.cache_level
        && a.use_thinking == b.use_thinking
        && a.history_thinking_stripped == b.history_thinking_stripped
        && a.context_editing_on == b.context_editing_on
}

impl PartialEq for AnthropicResend {
    fn eq(&self, other: &Self) -> bool {
        self.with_thinking == other.with_thinking
            && same_degrade_state(self.request_state, other.request_state)
            && self.next == other.next
            && self.note == other.note
    }
}

impl Eq for AnthropicResend {}

/// 给定一次失败（状态码 + 失败文本）与当前状态，下一步要不要重发、重发成什么样。
///
/// 返回 `None` = 不再降级，把这次失败抛给调用方（`ProviderRequestError`）。
///
/// 对齐 `src/agent/anthropic.ts:616-664`：
/// 1. 缓存阶梯（最多两圈）：`cacheLevel !== off && (400|422) && /cache_control|…/i`
///    → full → minimal → off；off 记 `cacheControlUnsupported`，minimal 记 `noteGatewayMinimalCache`。
/// 2. context editing（一次）：`(400|422) && /context[-_]management|clear_tool_uses|context editing/i`。
/// 3. thinking（一次）：`useThinking && (400|422) && /thinking|budget_tokens/i`；
///    签名类报错只剥历史（重发时 `withThinking=false`，但 `useThinking` 保持），
///    其余记住不支持并 `useThinking=false`。
pub fn anthropic_degrade_step(
    status: u16,
    failure_text: &str,
    current: AnthropicDegradeState,
) -> Option<AnthropicResend> {
    // `!response.ok` 的守卫：2xx 不进降级
    if (200..300).contains(&status) {
        return None;
    }
    let bad_request = status == 400 || status == 422;
    let mut state = current;

    if state.phase == AnthropicPhase::CacheLadder {
        if bad_request
            && state.cache_level != CacheLevel::Off
            && looks_like_cache_rejection(failure_text)
        {
            let (level, note) = if state.cache_level == CacheLevel::Full {
                (CacheLevel::Minimal, DegradeNote::GatewayMinimalCache)
            } else {
                (CacheLevel::Off, DegradeNote::CacheControlUnsupported)
            };
            state.cache_level = level;
            return Some(AnthropicResend {
                with_thinking: state.use_thinking,
                request_state: state.request_state(state.use_thinking),
                next: state,
                note,
            });
        }
        state.phase = AnthropicPhase::ContextEditing;
    }

    if state.phase == AnthropicPhase::ContextEditing {
        if bad_request
            && state.context_editing_on
            && looks_like_context_editing_rejection(failure_text)
        {
            state.context_editing_on = false;
            state.phase = AnthropicPhase::Thinking;
            return Some(AnthropicResend {
                with_thinking: state.use_thinking,
                request_state: state.request_state(state.use_thinking),
                next: state,
                note: DegradeNote::ContextEditingUnsupported,
            });
        }
        state.phase = AnthropicPhase::Thinking;
    }

    if state.phase == AnthropicPhase::Thinking
        && bad_request
        && state.use_thinking
        && looks_like_thinking_rejection(failure_text)
    {
        let signature = looks_like_signature_rejection(failure_text);
        let note = if signature {
            DegradeNote::HistoryThinkingRejected
        } else {
            state.use_thinking = false;
            DegradeNote::ThinkingUnsupported
        };
        state.phase = AnthropicPhase::Done;
        return Some(AnthropicResend {
            // 无论哪一支，重发都不带 thinking
            with_thinking: false,
            request_state: state.request_state(false),
            next: state,
            note,
        });
    }

    None
}

/// responses 增量链失效回落：`!ok && incrementalActive && (400|404)` → 全量重发一次。
///
/// 注意判据是 `incrementalActive`（给了 `incremental` 对象就算开），不是「链可用」：
/// 链首请求被 400/404 拒也会重发一次（`store:true` 保留，重新成为链首）。
pub fn responses_should_resend_full(status: u16, incremental_active: bool) -> bool {
    !(200..300).contains(&status) && incremental_active && (status == 400 || status == 404)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // ---- 鉴权头 ----

    #[test]
    fn auth_headers_follow_the_style_then_the_fallback() {
        assert_eq!(
            build_auth_headers(Some("k"), None, AuthFallback::XApiKey),
            vec![("x-api-key".to_owned(), "k".to_owned())]
        );
        assert_eq!(
            build_auth_headers(Some("k"), None, AuthFallback::Bearer),
            vec![("authorization".to_owned(), "Bearer k".to_owned())]
        );
        assert_eq!(
            build_auth_headers(Some("k"), Some(AuthStyle::Bearer), AuthFallback::XApiKey),
            vec![("authorization".to_owned(), "Bearer k".to_owned())]
        );
        assert_eq!(
            build_auth_headers(Some("k"), Some(AuthStyle::ApiKey), AuthFallback::Bearer),
            vec![("api-key".to_owned(), "k".to_owned())]
        );
        assert_eq!(
            build_auth_headers(
                Some("k"),
                Some(AuthStyle::BedrockApiKey),
                AuthFallback::Bearer
            ),
            vec![("authorization".to_owned(), "Bedrock-API-Key k".to_owned())]
        );
        // "none"：鉴权完全交给 extraHeaders
        assert!(
            build_auth_headers(Some("k"), Some(AuthStyle::None), AuthFallback::Bearer).is_empty()
        );
    }

    #[test]
    fn an_empty_api_key_means_no_auth_header() {
        for style in [
            None,
            Some(AuthStyle::Bearer),
            Some(AuthStyle::ApiKey),
            Some(AuthStyle::BedrockApiKey),
        ] {
            assert!(build_auth_headers(None, style, AuthFallback::XApiKey).is_empty());
            assert!(build_auth_headers(Some(""), style, AuthFallback::Bearer).is_empty());
        }
    }

    // ---- extraHeaders ----

    #[test]
    fn extra_headers_override_in_place_and_append_new_keys() {
        let base = vec![
            ("content-type".to_owned(), "application/json".to_owned()),
            ("x-api-key".to_owned(), "old".to_owned()),
        ];
        let extra = vec![
            ("x-api-key".to_owned(), "new".to_owned()),
            ("x-extra".to_owned(), "1".to_owned()),
        ];
        assert_eq!(
            merge_extra_headers(&base, Some(&extra)),
            vec![
                ("content-type".to_owned(), "application/json".to_owned()),
                ("x-api-key".to_owned(), "new".to_owned()),
                ("x-extra".to_owned(), "1".to_owned()),
            ]
        );
        // 没有 extra：原样返回
        assert_eq!(merge_extra_headers(&base, None), base);
        assert_eq!(merge_extra_headers(&base, Some(&Vec::new())), base);
    }

    #[test]
    fn extra_headers_override_is_case_sensitive_like_object_spread() {
        let base = vec![("x-api-key".to_owned(), "old".to_owned())];
        let extra = vec![("X-API-Key".to_owned(), "new".to_owned())];
        // JS 的 `{...base, ...extra}` 是精确键匹配：大小写不同就是两个键
        assert_eq!(
            merge_extra_headers(&base, Some(&extra)),
            vec![
                ("x-api-key".to_owned(), "old".to_owned()),
                ("X-API-Key".to_owned(), "new".to_owned()),
            ]
        );
    }

    #[test]
    fn attempt_headers_are_added_only_when_absent_case_insensitively() {
        let base = vec![("content-type".to_owned(), "application/json".to_owned())];
        assert_eq!(
            with_attempt_headers(&base, "id-1"),
            vec![
                ("content-type".to_owned(), "application/json".to_owned()),
                ("x-request-id".to_owned(), "id-1".to_owned()),
                ("user-agent".to_owned(), MEOWCODE_USER_AGENT.to_owned()),
            ]
        );

        // 用户显式配置的同名头优先（大小写不敏感地认「已经有了」）
        let custom = vec![
            ("X-Request-Id".to_owned(), "mine".to_owned()),
            ("User-Agent".to_owned(), "custom".to_owned()),
        ];
        assert_eq!(with_attempt_headers(&custom, "id-2"), custom);
    }

    // ---- 可重试状态码 ----

    #[test]
    fn only_the_documented_statuses_retry() {
        for status in [408u16, 429, 500, 502, 503, 504, 529] {
            assert!(is_retryable_status(status), "{status} should retry");
        }
        for status in [
            200u16, 204, 301, 400, 401, 403, 404, 409, 422, 501, 505, 599,
        ] {
            assert!(!is_retryable_status(status), "{status} should not retry");
        }
    }

    // ---- Retry-After ----

    #[test]
    fn retry_after_accepts_seconds_with_js_number_semantics() {
        assert_eq!(parse_retry_after(Some("2"), 0), Some(2000));
        assert_eq!(parse_retry_after(Some("0"), 0), Some(0));
        assert_eq!(parse_retry_after(Some("1.5"), 0), Some(1500));
        assert_eq!(parse_retry_after(Some(" 3 "), 0), Some(3000));
        assert_eq!(parse_retry_after(Some("1e1"), 0), Some(10_000));
        assert_eq!(parse_retry_after(Some(".5"), 0), Some(500));
        assert_eq!(parse_retry_after(Some("5."), 0), Some(5000));
        // 负数被 `Math.max(0, …)` 夹到 0
        assert_eq!(parse_retry_after(Some("-5"), 0), Some(0));
        // 纯空白：`Number("   ")` = 0
        assert_eq!(parse_retry_after(Some("   "), 0), Some(0));
        // 0x / 0b / 0o
        assert_eq!(parse_retry_after(Some("0x10"), 0), Some(16_000));
        assert_eq!(parse_retry_after(Some("0b101"), 0), Some(5000));
        assert_eq!(parse_retry_after(Some("0o17"), 0), Some(15_000));
    }

    #[test]
    fn retry_after_rejects_what_js_number_rejects() {
        for value in ["abc", "1 2", "1_000", "0x", "1e", ".", "-0x10", "12abc"] {
            assert_eq!(
                parse_retry_after(Some(value), 0),
                None,
                "{value} should not parse as a number or a date"
            );
        }
        // Infinity 不是有限数：落到日期分支，也解析不了
        assert_eq!(parse_retry_after(Some("Infinity"), 0), None);
        // 空串与缺省：`if (!value) return undefined`
        assert_eq!(parse_retry_after(Some(""), 0), None);
        assert_eq!(parse_retry_after(None, 0), None);
    }

    #[test]
    fn retry_after_accepts_http_dates_and_clamps_to_zero() {
        let imf = parse_http_date("Sun, 06 Nov 1994 08:49:37 GMT").expect("imf-fixdate");
        assert_eq!(imf, 784_111_777_000);
        // 日期已经过去：`Math.max(0, date - now)`
        assert_eq!(
            parse_retry_after(Some("Sun, 06 Nov 1994 08:49:37 GMT"), imf + 5_000),
            Some(0)
        );
        // 未来：返回差值
        assert_eq!(
            parse_retry_after(Some("Sun, 06 Nov 1994 08:49:37 GMT"), imf - 5_000),
            Some(5_000)
        );
        // RFC 850（两位年份）
        assert_eq!(
            parse_http_date("Sunday, 06-Nov-94 08:49:37 GMT"),
            Some(784_111_777_000)
        );
        // asctime（按 UTC 解析；V8 当本地时间，差一个本地偏移）
        assert_eq!(
            parse_http_date("Sun Nov  6 08:49:37 1994"),
            Some(784_111_777_000)
        );
        // 时区缩写与数字偏移（V8 认的那几个）
        assert_eq!(
            parse_http_date("Sun, 06 Nov 1994 08:49:37 UTC"),
            Some(784_111_777_000)
        );
        assert_eq!(
            parse_http_date("Sun, 06 Nov 1994 08:49:37 PST"),
            Some(784_140_577_000)
        );
        assert_eq!(
            parse_http_date("Sun, 06 Nov 1994 08:49:37 EST"),
            Some(784_129_777_000)
        );
        assert_eq!(
            parse_http_date("Sun, 06 Nov 1994 08:49:37 +0800"),
            Some(784_082_977_000)
        );
        // 不认的时区
        assert_eq!(parse_http_date("Sun, 06 Nov 1994 08:49:37 XYZ"), None);
    }

    // ---- 重试判定 ----

    fn retry() -> RetryOptions {
        RetryOptions::default()
    }

    #[test]
    fn the_defaults_match_the_node_layer() {
        let options = RetryOptions::default();
        assert_eq!(options.attempts, 3);
        assert_eq!(options.base_delay_ms, 600);
        assert_eq!(options.max_delay_ms, 30_000);
        assert_eq!(options.timeout_ms, 45_000);
        // `Math.max(1, attempts ?? 3)`：辅助请求传 1 = 失败不重试
        assert_eq!(retry().with_attempts(None).attempts, 3);
        assert_eq!(retry().with_attempts(Some(1)).attempts, 1);
        assert_eq!(retry().with_attempts(Some(0)).attempts, 1);
        assert_eq!(retry().with_attempts(Some(5)).attempts, 5);
    }

    #[test]
    fn a_non_retryable_status_is_returned_as_is() {
        for status in [200u16, 400, 401, 403, 404, 422, 501] {
            assert_eq!(
                after_response(&retry(), 1, status, None),
                RetryDecision::Respond
            );
        }
    }

    #[test]
    fn retryable_statuses_back_off_exponentially_until_the_last_attempt() {
        let options = retry();
        assert_eq!(
            after_response(&options, 1, 500, None),
            RetryDecision::Retry { delay_ms: 600 }
        );
        assert_eq!(
            after_response(&options, 2, 429, None),
            RetryDecision::Retry { delay_ms: 1200 }
        );
        // 最后一次尝试：不再重试，响应原样交给调用方
        assert_eq!(
            after_response(&options, 3, 503, None),
            RetryDecision::Respond
        );
    }

    #[test]
    fn retry_after_wins_over_the_backoff_and_is_clamped_by_max_delay() {
        let options = retry();
        // `retryAfter ?? 指数退避`：0 也照用
        assert_eq!(
            after_response(&options, 1, 429, Some(0)),
            RetryDecision::Retry { delay_ms: 0 }
        );
        assert_eq!(
            after_response(&options, 1, 429, Some(2_000)),
            RetryDecision::Retry { delay_ms: 2_000 }
        );
        // `Math.min(…, maxDelayMs)`
        assert_eq!(
            after_response(&options, 1, 429, Some(120_000)),
            RetryDecision::Retry { delay_ms: 30_000 }
        );
        // 指数退避本身也夹在 maxDelay 内
        let slow = RetryOptions {
            attempts: 10,
            base_delay_ms: 20_000,
            ..retry()
        };
        assert_eq!(
            after_response(&slow, 3, 500, None),
            RetryDecision::Retry { delay_ms: 30_000 }
        );
    }

    #[test]
    fn transport_failures_back_off_without_the_max_delay_clamp() {
        let options = RetryOptions {
            attempts: 10,
            base_delay_ms: 20_000,
            ..retry()
        };
        // 传输层分支只有 `baseDelayMs * 2 ** (attempt - 1)`，不夹 maxDelay
        assert_eq!(
            after_transport_error(&options, 3),
            RetryDecision::Retry { delay_ms: 80_000 }
        );
        assert_eq!(after_transport_error(&options, 10), RetryDecision::Fail);
        assert_eq!(
            after_transport_error(&retry(), 1),
            RetryDecision::Retry { delay_ms: 600 }
        );
        assert_eq!(after_transport_error(&retry(), 3), RetryDecision::Fail);
    }

    // ---- 代理 ----

    #[test]
    fn proxy_urls_are_normalized_like_new_url() {
        assert_eq!(
            normalize_proxy_url("127.0.0.1:7890"),
            Some("http://127.0.0.1:7890".to_owned())
        );
        assert_eq!(
            normalize_proxy_url("  http://proxy.local:8080/  "),
            Some("http://proxy.local:8080".to_owned())
        );
        // 默认端口被 URL 抹掉
        assert_eq!(
            normalize_proxy_url("http://proxy.local:80"),
            Some("http://proxy.local".to_owned())
        );
        assert_eq!(
            normalize_proxy_url("https://proxy.local:443"),
            Some("https://proxy.local".to_owned())
        );
        // 账号密码不进 host
        assert_eq!(
            normalize_proxy_url("http://user:pass@proxy.local:8080"),
            Some("http://proxy.local:8080".to_owned())
        );
        // 路径保留（只去尾部斜杠）
        assert_eq!(
            normalize_proxy_url("http://proxy.local:8080/path/"),
            Some("http://proxy.local:8080/path".to_owned())
        );
        // 非 http/https、非法地址、空串
        assert_eq!(normalize_proxy_url("socks5://proxy.local:1080"), None);
        assert_eq!(normalize_proxy_url("http://not a url"), None);
        assert_eq!(normalize_proxy_url("http://:8080"), None);
        assert_eq!(normalize_proxy_url(""), None);
        assert_eq!(normalize_proxy_url("   "), None);
    }

    #[test]
    fn no_proxy_matching_covers_the_documented_forms() {
        assert!(should_bypass_proxy(
            "http://localhost:11434/v1",
            "localhost"
        ));
        assert!(should_bypass_proxy("http://api.local/v1", ".local"));
        assert!(should_bypass_proxy("http://api.local/v1", "api.local:8080"));
        assert!(should_bypass_proxy("http://anything/v1", "*"));
        assert!(!should_bypass_proxy("http://api.example.com/v1", "local"));
        assert!(!should_bypass_proxy("http://api.example.com/v1", ""));
        // 解析不了的 target 不绕过
        assert!(!should_bypass_proxy("not a url", "localhost"));
    }

    #[test]
    fn proxy_resolution_follows_the_mode() {
        let env = |name: &str| match name {
            "HTTPS_PROXY" => Some("http://env-proxy:8080".to_owned()),
            "NO_PROXY" => Some("localhost,127.0.0.1".to_owned()),
            _ => None,
        };
        // direct：永远直连
        assert_eq!(
            resolve_proxy_url(&ProxyConfig::default(), &env, Some("http://localhost/v1")),
            None
        );
        // manual：只认手填的地址
        let manual = ProxyConfig {
            mode: ProxyMode::Manual,
            url: "manual-proxy:7890".to_owned(),
        };
        assert_eq!(
            resolve_proxy_url(&manual, &env, None),
            Some("http://manual-proxy:7890".to_owned())
        );
        // system：读环境变量，NO_PROXY 里的目标绕过
        let system = ProxyConfig {
            mode: ProxyMode::System,
            url: String::new(),
        };
        assert_eq!(
            resolve_proxy_url(&system, &env, Some("http://api.example.com/v1")),
            Some("http://env-proxy:8080".to_owned())
        );
        assert_eq!(
            resolve_proxy_url(&system, &env, Some("http://localhost:11434/v1")),
            None
        );
        // system 但没有任何环境变量：直连
        assert_eq!(resolve_proxy_url(&system, &|_: &str| None, None), None);
    }

    // ---- SSE 分帧 ----

    #[test]
    fn only_trimmed_data_lines_become_frames() {
        assert_eq!(frame_data("data: {\"a\":1}"), Some("{\"a\":1}"));
        assert_eq!(frame_data("  data:   [DONE]  "), Some("[DONE]"));
        assert_eq!(frame_data("data:{\"a\":1}"), Some("{\"a\":1}"));
        assert_eq!(frame_data("event: ping"), None);
        assert_eq!(frame_data(": keepalive"), None);
        assert_eq!(frame_data(""), None);
        assert!(is_done_frame("[DONE]"));
        assert!(!is_done_frame("[done]"));
    }

    #[test]
    fn lines_split_on_lf_with_an_optional_cr() {
        let mut splitter = LineSplitter::default();
        assert_eq!(
            splitter.push(b"data: a\r\ndata: b\n"),
            vec!["data: a".to_owned(), "data: b".to_owned()]
        );
        assert_eq!(splitter.take_tail(), None);

        // `\r` 与 `\n` 被分块切开：仍然合成一行
        let mut splitter = LineSplitter::default();
        assert!(splitter.push(b"data: a\r").is_empty());
        assert_eq!(splitter.push(b"\ndata: b"), vec!["data: a".to_owned()]);
        assert_eq!(splitter.take_tail(), Some("data: b".to_owned()));

        // 孤立的 `\r`（后面没有 `\n`）不切行
        let mut splitter = LineSplitter::default();
        assert_eq!(splitter.push(b"a\rb\n"), vec!["a\rb".to_owned()]);
    }

    #[test]
    fn a_multibyte_character_split_across_chunks_survives() {
        let text = "data: {\"content\":\"你好\"}\n";
        let bytes = text.as_bytes();
        // 在「好」的 UTF-8 字节中间切开
        let cut = bytes
            .iter()
            .position(|byte| *byte == 0xE5)
            .expect("the second character starts with 0xE5")
            + 1;
        let mut splitter = LineSplitter::default();
        assert!(splitter.push(&bytes[..cut]).is_empty());
        assert_eq!(
            splitter.push(&bytes[cut..]),
            vec!["data: {\"content\":\"你好\"}".to_owned()]
        );
    }

    // ---- 降级判定：正则分支 ----

    #[test]
    fn the_cache_rejection_pattern_covers_every_branch() {
        for text in [
            "cache_control: too many breakpoints",
            "unknown field cache_control",
            "prompt caching is not supported",
            "prompt-caching is not supported",
            "prompt caching not supported",
            "unknown cache type",
            "invalid cache block",
            "CACHE_CONTROL is unknown",
            "Prompt Caching disabled",
        ] {
            assert!(looks_like_cache_rejection(text), "{text} should match");
        }
        for text in [
            "",
            "model not found",
            "prompt is too long",
            // `.` 不跨行
            "unknown\ncache",
            "invalid\r\ncache",
        ] {
            assert!(!looks_like_cache_rejection(text), "{text} should not match");
        }
    }

    #[test]
    fn the_context_editing_pattern_covers_every_branch() {
        for text in [
            "context_management: unknown field",
            "context-management is not supported",
            "clear_tool_uses_20250919 is unknown",
            "context editing is not enabled",
            "Context Editing not allowed",
        ] {
            assert!(
                looks_like_context_editing_rejection(text),
                "{text} should match"
            );
        }
        for text in ["", "cache_control: bad", "context window exceeded"] {
            assert!(
                !looks_like_context_editing_rejection(text),
                "{text} should not match"
            );
        }
    }

    #[test]
    fn the_thinking_pattern_covers_every_branch() {
        for text in [
            "thinking is not supported",
            "budget_tokens must be >= 1024",
            "THINKING: unknown field",
        ] {
            assert!(looks_like_thinking_rejection(text), "{text} should match");
        }
        for text in ["", "cache_control: bad", "max_tokens is too small"] {
            assert!(
                !looks_like_thinking_rejection(text),
                "{text} should not match"
            );
        }
    }

    #[test]
    fn the_signature_pattern_covers_every_branch() {
        for text in [
            "invalid signature",
            "redacted_thinking block is not allowed",
            "thinking block is not allowed",
            "block thinking is not allowed",
            "Signature verification failed",
        ] {
            assert!(looks_like_signature_rejection(text), "{text} should match");
        }
        for text in [
            "",
            "thinking is not supported",
            // `.` 不跨行
            "thinking\nblock",
            "budget_tokens must be >= 1024",
        ] {
            assert!(
                !looks_like_signature_rejection(text),
                "{text} should not match"
            );
        }
    }

    // ---- 降级判定：anthropic 阶梯 ----

    fn ladder(
        cache_level: CacheLevel,
        use_thinking: bool,
        context_editing_on: bool,
    ) -> AnthropicDegradeState {
        AnthropicDegradeState {
            cache_level,
            use_thinking,
            history_thinking_stripped: false,
            context_editing_on,
            phase: AnthropicPhase::CacheLadder,
        }
    }

    #[test]
    fn the_cache_ladder_walks_full_then_minimal_then_off() {
        let start = ladder(CacheLevel::Full, false, false);
        let first = anthropic_degrade_step(400, "cache_control: too many", start)
            .expect("full should degrade to minimal");
        assert_eq!(first.next.cache_level, CacheLevel::Minimal);
        assert_eq!(first.note, DegradeNote::GatewayMinimalCache);
        assert_eq!(first.request_state.cache_level, CacheLevel::Minimal);
        // 阶梯阶段没跑完，下一轮还从缓存判起
        assert_eq!(first.next.phase, AnthropicPhase::CacheLadder);

        let second = anthropic_degrade_step(400, "unknown field cache_control", first.next)
            .expect("minimal should degrade to off");
        assert_eq!(second.next.cache_level, CacheLevel::Off);
        assert_eq!(second.note, DegradeNote::CacheControlUnsupported);

        // 已经 off：不再降级
        assert_eq!(
            anthropic_degrade_step(400, "unknown field cache_control", second.next),
            None
        );
    }

    #[test]
    fn the_cache_ladder_only_fires_on_400_and_422() {
        let start = ladder(CacheLevel::Full, false, false);
        for status in [400u16, 422] {
            assert!(anthropic_degrade_step(status, "cache_control: bad", start).is_some());
        }
        for status in [200u16, 401, 403, 404, 429, 500, 502, 503] {
            assert_eq!(
                anthropic_degrade_step(status, "cache_control: bad", start),
                None,
                "{status} must not degrade"
            );
        }
    }

    #[test]
    fn a_gateway_already_at_minimal_goes_straight_to_off() {
        let start = ladder(CacheLevel::Minimal, false, false);
        let step = anthropic_degrade_step(400, "cache_control: bad", start).expect("degrade");
        assert_eq!(step.next.cache_level, CacheLevel::Off);
        assert_eq!(step.note, DegradeNote::CacheControlUnsupported);
    }

    #[test]
    fn context_editing_degrades_once_after_the_cache_ladder() {
        let start = ladder(CacheLevel::Off, false, true);
        let step = anthropic_degrade_step(400, "context_management: unknown field", start)
            .expect("context editing should degrade");
        assert!(!step.next.context_editing_on);
        assert_eq!(step.note, DegradeNote::ContextEditingUnsupported);
        assert_eq!(step.next.phase, AnthropicPhase::Thinking);
        assert!(!step.request_state.context_editing_on);

        // 同一段文本不会再触发第二次
        assert_eq!(
            anthropic_degrade_step(400, "context_management: unknown field", step.next),
            None
        );
    }

    #[test]
    fn thinking_degrades_and_remembers_the_right_thing() {
        // 非签名类：记住「端点整体不支持」，useThinking 置 false
        let start = ladder(CacheLevel::Off, true, false);
        let step = anthropic_degrade_step(400, "thinking is not supported", start)
            .expect("thinking should degrade");
        assert_eq!(step.note, DegradeNote::ThinkingUnsupported);
        assert!(!step.next.use_thinking);
        assert!(!step.with_thinking);
        assert!(!step.request_state.use_thinking);

        // 签名类：只剥历史，useThinking 保持（下次新回合照常思考）
        let start = ladder(CacheLevel::Off, true, false);
        let step = anthropic_degrade_step(422, "thinking block signature is invalid", start)
            .expect("signature should degrade");
        assert_eq!(step.note, DegradeNote::HistoryThinkingRejected);
        assert!(step.next.use_thinking, "the parameter stays on");
        assert!(!step.with_thinking, "but the resend strips history");
        assert!(!step.request_state.use_thinking);
    }

    #[test]
    fn thinking_only_degrades_when_it_was_on() {
        let start = ladder(CacheLevel::Off, false, false);
        assert_eq!(
            anthropic_degrade_step(400, "thinking is not supported", start),
            None
        );
    }

    #[test]
    fn the_three_phases_run_in_order_on_the_same_failure() {
        // 一段文本同时命中缓存与 context editing：缓存阶梯先走，context editing 下一轮再走
        let start = ladder(CacheLevel::Full, true, true);
        let first = anthropic_degrade_step(400, "cache_control and context_management", start)
            .expect("cache first");
        assert_eq!(first.note, DegradeNote::GatewayMinimalCache);
        assert!(first.next.context_editing_on, "context editing untouched");

        // 缓存阶梯走完（off）之后，同一段文本轮到 context editing
        let off = AnthropicDegradeState {
            cache_level: CacheLevel::Off,
            ..first.next
        };
        let second = anthropic_degrade_step(400, "cache_control and context_management", off)
            .expect("context editing next");
        assert_eq!(second.note, DegradeNote::ContextEditingUnsupported);

        // 再往后是 thinking
        let third = anthropic_degrade_step(400, "thinking is not supported", second.next)
            .expect("thinking last");
        assert_eq!(third.note, DegradeNote::ThinkingUnsupported);
        assert_eq!(third.next.phase, AnthropicPhase::Done);
        assert_eq!(
            anthropic_degrade_step(400, "thinking is not supported", third.next),
            None
        );
    }

    #[test]
    fn a_successful_response_never_degrades() {
        let start = ladder(CacheLevel::Full, true, true);
        for status in [200u16, 201, 204, 299] {
            assert_eq!(
                anthropic_degrade_step(status, "cache_control: bad", start),
                None
            );
        }
    }

    // ---- 降级记忆 ----

    #[test]
    fn memory_seeds_the_starting_state() {
        let mut memory = DegradeMemory::default();
        memory.note("gw", DegradeNote::GatewayMinimalCache);
        memory.note("gw", DegradeNote::HistoryThinkingRejected);
        memory.note("gw", DegradeNote::ContextEditingUnsupported);

        let base = DegradeState {
            cache_level: CacheLevel::Full,
            use_thinking: true,
            history_thinking_stripped: false,
            context_editing_on: true,
        };
        let seeded = memory.anthropic_initial_state("gw", base);
        assert_eq!(seeded.cache_level, CacheLevel::Minimal);
        assert!(seeded.history_thinking_stripped);
        assert!(!seeded.context_editing_on);
        assert!(seeded.use_thinking);

        // cache_control 都被拒过：直接 off
        memory.note("gw", DegradeNote::CacheControlUnsupported);
        assert_eq!(
            memory.anthropic_initial_state("gw", base).cache_level,
            CacheLevel::Off
        );
        // thinking 被拒过：参数也不发
        memory.note("gw", DegradeNote::ThinkingUnsupported);
        assert!(!memory.anthropic_initial_state("gw", base).use_thinking);
        // 别的 provider 不受影响
        assert!(same_degrade_state(
            memory.anthropic_initial_state("other", base),
            base
        ));
    }

    // ---- responses 回落 ----

    #[test]
    fn the_incremental_chain_falls_back_on_400_and_404_only() {
        for status in [400u16, 404] {
            assert!(responses_should_resend_full(status, true));
        }
        for status in [200u16, 401, 403, 422, 429, 500, 502, 503] {
            assert!(
                !responses_should_resend_full(status, true),
                "{status} must not trigger the full resend"
            );
        }
        // 没开增量：链失效也无从回落
        assert!(!responses_should_resend_full(400, false));
        assert!(!responses_should_resend_full(404, false));
    }

    // ---- 协议分派 ----

    #[test]
    fn protocol_names_round_trip_with_a_chat_completions_default() {
        assert_eq!(Protocol::parse(None), Protocol::ChatCompletions);
        assert_eq!(Protocol::parse(Some("nope")), Protocol::ChatCompletions);
        assert_eq!(
            Protocol::parse(Some("anthropic-messages")),
            Protocol::AnthropicMessages
        );
        assert_eq!(
            Protocol::parse(Some("openai-responses")),
            Protocol::OpenAiResponses
        );
        assert_eq!(
            Protocol::ChatCompletions.as_str(),
            "openai-chat-completions"
        );
        assert_eq!(Protocol::AnthropicMessages.as_str(), "anthropic-messages");
        assert_eq!(Protocol::OpenAiResponses.as_str(), "openai-responses");
    }

    #[test]
    fn the_outbound_body_is_serialized_with_the_node_key_order() {
        let request = StreamRequest::post(
            "https://api.example.com/v1/chat/completions",
            vec![("content-type".to_owned(), "application/json".to_owned())],
            json!({ "model": "m", "messages": [], "stream": true }),
        );
        let http = request.to_http();
        assert_eq!(http.method, "POST");
        assert_eq!(
            String::from_utf8(http.body).expect("utf8"),
            "{\"model\":\"m\",\"messages\":[],\"stream\":true}"
        );
    }
}
