//! 第三方来源（ClawHub / SkillHub）的**只读**实现：列表、搜索、详情、游标分页。
//!
//! 对齐对象（只读参考）：`src/server/marketplace-thirdparty.ts` 的 `createThirdPartySource`。
//! 这里只搬 `list` / `detail` 两条读路径；`install` 要动插件系统与落盘，留给 P3。
//!
//! ## 必须与 Node 逐字节对齐的点
//!
//! - **重试不是 `fetchWithRetry`**：`fetchText` 自己有一圈重试——共 `retries + 1` 次尝试，
//!   第 N 次（从 0 数）之前等 `N * 1500ms`；`429` / `>= 500` / 其它非 2xx / 传输层失败**全部**
//!   会重试，只有 `MarketplaceError`（文件超限）立刻抛。所以这里用 `net::Transport` 自己发，
//!   不套 `net::Client::fetch_with_retry`（它的可重试状态码是固定那七个，退避是指数的）。
//! - **键序是契约**：条目按 `id → type → channel → name → description → category → source →
//!   upstream → slug → tags → version → entry → entryKind → downloads? → updatedAt? → iconUrl?`
//!   的顺序构造，`installed` 追加在末尾；`{ ...item, id, installed }` 里 `id` 已存在，
//!   所以保持原位、只换值。`serde_json` 开了 `preserve_order`，`Map` 的插入序就是序列化序。
//! - **JS 语义**：`\s` 的字符集、`trim()`、UTF-16 的 `length` / `slice`、`??` 与 `||` 的区别、
//!   `parseInt`、`String(number)`、真值判断——都按 JS 复刻，不按 Rust 直觉。
//!
//! ## 已知无法逐字节复刻的两处（刻意不猜）
//!
//! 1. **排序的次级键** `a.name.localeCompare(b.name)` 不带 locale 参数，用的是**运行时默认
//!    locale**（本机是 `zh-CN`，与 `en` 的 CJK / 重音次序不同）。这里钉死成 ICU4X 的 `en`
//!    （与 `meow-store::skills` 同一套）。纯 ASCII 名字两套规则一致，契约用例只造 ASCII 并列项。
//! 2. **上游 2xx 却不是 JSON**：`JSON.parse` 的 V8 报错文案只复刻了
//!    `Unexpected end of JSON input` 与 `Unexpected token 'x', "…" is not valid JSON` 两种形态，
//!    结构性错误（`Expected property name or '}' in JSON at position N`）没有复刻。

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine;
use futures_util::StreamExt;
use icu_collator::options::CollatorOptions;
use icu_collator::preferences::{CollationCaseFirst, CollationNumericOrdering};
use icu_collator::{Collator, CollatorPreferences};
use icu_locale_core::locale;
use meow_store::js;
use serde_json::{Map, Value};

/// HTTP 层复用 `meow-providers::net`（reqwest + rustls）。契约测试从这里拿 `Transport`
/// 与 `BoxFuture` 注入桩实现，生产路径用 `ReqwestTransport`。
pub use futures_util;
pub use futures_util::future::BoxFuture;
pub use meow_providers::net;

// ---------------------------------------------------------------------------
// 常量
// ---------------------------------------------------------------------------

/// 单文件大小上限。注意 Node 比的是 `text.length`（UTF-16 码元），不是字节数。
pub const MAX_FILE_BYTES: usize = 2 * 1024 * 1024;
/// 图标上限（这里是 `buffer.byteLength`，字节数）。
pub const MAX_ICON_BYTES: usize = 512 * 1024;
/// 每请求超时（`AbortSignal.timeout`）。
pub const FETCH_TIMEOUT_MS: u64 = 15_000;
/// 列表/搜索缓存 TTL（内存；`refresh=1` 强制失效）。
pub const CACHE_TTL_MS: u64 = 10 * 60 * 1000;
/// 列表每源取多少条。
pub const PAGE_SIZE: usize = 50;
/// 详情正文截断（UTF-16 码元）。
pub const DETAIL_MAX_CHARS: usize = 60_000;
/// 限流/瞬时错误重试次数（Node 的 `options.retries ?? 3`）。
pub const DEFAULT_RETRIES: u32 = 3;
/// 第 N 次尝试之前的等待：`attempt * 1500`。
const RETRY_DELAY_MS: u64 = 1_500;

pub const CLAWHUB_BASE: &str = "https://clawhub.ai";
pub const SKILLHUB_BASE: &str = "https://api.skillhub.cn";

/// `AbortSignal.timeout` 的报错文案（会原样出现在 500 的 `message` 里）。
const TIMEOUT_MESSAGE: &str = "The operation was aborted due to timeout";

// ---------------------------------------------------------------------------
// 来源与错误
// ---------------------------------------------------------------------------

/// 两个上游。条目 id 的前缀即来源（Windows 文件名不允许冒号，不能用 `clawhub:slug`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Source {
    Clawhub,
    Skillhub,
}

impl Source {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Clawhub => "clawhub",
            Self::Skillhub => "skillhub",
        }
    }

    /// `source` 查询参数只认这两个值；其余一律当没传（两个源都取）。
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "clawhub" => Some(Self::Clawhub),
            "skillhub" => Some(Self::Skillhub),
            _ => None,
        }
    }
}

/// `MarketplaceErrorCode`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarketplaceErrorCode {
    NotFound,
    NotManaged,
    InvalidId,
    InvalidInput,
    Conflict,
}

impl MarketplaceErrorCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotFound => "not_found",
            Self::NotManaged => "not_managed",
            Self::InvalidId => "invalid_id",
            Self::InvalidInput => "invalid_input",
            Self::Conflict => "conflict",
        }
    }
}

/// Node 侧抛出的两类错误：路由按类型映射状态码（`MarketplaceError` → 404/409/400，
/// 其它 `Error` → 500 `marketplace_failed`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ThirdPartyError {
    Marketplace {
        code: MarketplaceErrorCode,
        message: String,
    },
    /// 普通 `Error`：`message` 会原样进 500 响应体。
    Other(String),
}

impl ThirdPartyError {
    fn marketplace(code: MarketplaceErrorCode, message: impl Into<String>) -> Self {
        Self::Marketplace {
            code,
            message: message.into(),
        }
    }

    fn other(message: impl Into<String>) -> Self {
        Self::Other(message.into())
    }

    /// 路由用：`MarketplaceError` 的状态码。
    pub fn status(&self) -> Option<u16> {
        match self {
            Self::Marketplace { code, .. } => Some(match code {
                MarketplaceErrorCode::NotFound => 404,
                MarketplaceErrorCode::NotManaged | MarketplaceErrorCode::Conflict => 409,
                _ => 400,
            }),
            Self::Other(_) => None,
        }
    }

    pub fn message(&self) -> &str {
        match self {
            Self::Marketplace { message, .. } | Self::Other(message) => message,
        }
    }
}

impl std::fmt::Display for ThirdPartyError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.message())
    }
}

impl std::error::Error for ThirdPartyError {}

// ---------------------------------------------------------------------------
// JS 语义小工具
// ---------------------------------------------------------------------------

/// JS 的真值判断（`if (value)`）。
fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(number)) => number
            .as_f64()
            .is_some_and(|value| value != 0.0 && !value.is_nan()),
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Array(_)) | Some(Value::Object(_)) => true,
    }
}

/// `String(value)`：模板字符串与 `localeCompare` 的隐式转换。
fn js_string_of(value: Option<&Value>) -> String {
    match value {
        None => "undefined".to_owned(),
        Some(Value::Null) => "null".to_owned(),
        Some(Value::String(text)) => text.clone(),
        Some(Value::Bool(flag)) => flag.to_string(),
        Some(Value::Number(number)) => js_number_to_string(number.as_f64().unwrap_or(f64::NAN)),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| match item {
                Value::Null => String::new(),
                other => js_string_of(Some(other)),
            })
            .collect::<Vec<_>>()
            .join(","),
        Some(Value::Object(_)) => "[object Object]".to_owned(),
    }
}

/// `Number(text)`；十六进制等冷门字面量按 NaN 处理（与 `routes.rs` 的同名函数同口径）。
fn js_number(text: &str) -> f64 {
    let trimmed = js::trim_js(text);
    if trimmed.is_empty() {
        return 0.0;
    }
    match trimmed {
        "Infinity" | "+Infinity" => return f64::INFINITY,
        "-Infinity" => return f64::NEG_INFINITY,
        _ => {}
    }
    let body = trimmed.strip_prefix(['+', '-']).unwrap_or(trimmed);
    if body.is_empty()
        || !body
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'.' | b'e' | b'E' | b'+' | b'-'))
    {
        return f64::NAN;
    }
    trimmed.parse::<f64>().unwrap_or(f64::NAN)
}

/// `Number(value)`：数值化（`b.downloads - a.downloads` 走的就是它）。
fn js_number_of(value: Option<&Value>) -> f64 {
    match value {
        // `?? 0`：null / undefined 都归 0
        None | Some(Value::Null) => 0.0,
        Some(Value::Bool(flag)) => {
            if *flag {
                1.0
            } else {
                0.0
            }
        }
        Some(Value::Number(number)) => number.as_f64().unwrap_or(f64::NAN),
        Some(Value::String(text)) => js_number(text),
        Some(Value::Array(items)) => {
            if items.is_empty() {
                0.0
            } else if items.len() == 1 {
                js_number_of(Some(&items[0]))
            } else {
                f64::NAN
            }
        }
        Some(Value::Object(_)) => f64::NAN,
    }
}

/// `Number.parseInt(text, 10)`：跳过前导空白、允许一个符号、吃掉连续数字。
fn js_parse_int(text: &str) -> f64 {
    let trimmed = js::trim_js(text);
    let mut chars = trimmed.chars().peekable();
    let mut sign = 1.0;
    if let Some(&first) = chars.peek() {
        if first == '+' || first == '-' {
            if first == '-' {
                sign = -1.0;
            }
            chars.next();
        }
    }
    let digits: String = chars.take_while(char::is_ascii_digit).collect();
    if digits.is_empty() {
        return f64::NAN;
    }
    sign * digits.parse::<f64>().unwrap_or(f64::NAN)
}

/// `String(number)`：整数走十进制展开，大数走指数写法（`1e+21`）。
fn js_number_to_string(value: f64) -> String {
    if value.is_nan() {
        return "NaN".to_owned();
    }
    if value.is_infinite() {
        return if value > 0.0 { "Infinity" } else { "-Infinity" }.to_owned();
    }
    if value == 0.0 {
        return "0".to_owned();
    }
    if value.fract() == 0.0 && value.abs() < 1e21 {
        return format!("{value:.0}");
    }
    let rendered = format!("{value:e}");
    // Rust 的 `{:e}` 是 `1e21`，JS 是 `1e+21`
    match rendered.split_once('e') {
        Some((mantissa, exponent)) => {
            if exponent.starts_with('-') {
                format!("{mantissa}e{exponent}")
            } else {
                format!("{mantissa}e+{exponent}")
            }
        }
        None => rendered,
    }
}

/// `text.slice(0, limit)`（UTF-16 码元）。切在代理对中间时 JS 会留下孤立代理，
/// Rust 存不下——这里整字保留，是已知偏差。
fn utf16_prefix(text: &str, limit: usize) -> &str {
    let mut units = 0;
    for (offset, character) in text.char_indices() {
        let next = units + character.len_utf16();
        if next > limit {
            return &text[..offset];
        }
        units = next;
        if units == limit {
            return &text[..offset + character.len_utf8()];
        }
    }
    text
}

/// `JSON.parse`：只复刻 V8 的两种报错形态（见模块文档）。
fn json_parse(text: &str) -> Result<Value, ThirdPartyError> {
    serde_json::from_str::<Value>(text).map_err(|error| {
        if js::trim_js(text).is_empty() {
            return ThirdPartyError::other("Unexpected end of JSON input");
        }
        let position = error.column().saturating_sub(1).min(text.len());
        let mut at = position;
        while !text.is_char_boundary(at) {
            at -= 1;
        }
        let at = text[at..].chars().next().unwrap_or(' ');
        let snippet = if js::utf16_len(text) <= 16 {
            text.to_owned()
        } else {
            format!("{}...", utf16_prefix(text, 10))
        };
        ThirdPartyError::other(format!(
            "Unexpected token '{at}', \"{snippet}\" is not valid JSON"
        ))
    })
}

// ---------------------------------------------------------------------------
// URL 构造（`new URL(path, base)` + `searchParams.set`）
// ---------------------------------------------------------------------------

/// `URLSearchParams` 的序列化：空格变 `+`，其余按 UTF-8 百分号编码（`A-Za-z0-9*-._` 保留）。
fn form_urlencode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'*' | b'-' | b'.' | b'_' => {
                out.push(*byte as char);
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// `encodeURIComponent`。
fn encode_uri_component(text: &str) -> String {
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

/// 一个带 `searchParams` 的 URL。`set` 与 `URLSearchParams.set` 同语义：
/// 同名替换并**保持原位**，新键追加。
struct Url {
    base: String,
    params: Vec<(String, String)>,
}

impl Url {
    fn new(base: impl Into<String>) -> Self {
        Self {
            base: base.into(),
            params: Vec::new(),
        }
    }

    fn set(&mut self, key: &str, value: &str) {
        match self.params.iter_mut().find(|(name, _)| name == key) {
            Some(slot) => slot.1 = value.to_owned(),
            None => self.params.push((key.to_owned(), value.to_owned())),
        }
    }

    fn has(&self, key: &str) -> bool {
        self.params.iter().any(|(name, _)| name == key)
    }

    fn to_url(&self) -> String {
        if self.params.is_empty() {
            return self.base.clone();
        }
        let query = self
            .params
            .iter()
            .map(|(key, value)| format!("{}={}", form_urlencode(key), form_urlencode(value)))
            .collect::<Vec<_>>()
            .join("&");
        format!("{}?{query}", self.base)
    }
}

// ---------------------------------------------------------------------------
// 选项与结果
// ---------------------------------------------------------------------------

/// 退避等待的注入点（契约测试换成不真的睡，尝试次数不变）。
pub type Sleep = Arc<dyn Fn(u64) -> futures_util::future::BoxFuture<'static, ()> + Send + Sync>;

/// `ThirdPartySourceOptions`。
#[derive(Clone)]
pub struct ThirdPartyOptions {
    /// 限流/瞬时错误重试次数（Node 的 `options.retries ?? 3`）。
    pub retries: u32,
    pub clawhub_base: String,
    pub skillhub_base: String,
    /// `None` = 用 `tokio::time::sleep`。
    pub sleep: Option<Sleep>,
}

impl Default for ThirdPartyOptions {
    fn default() -> Self {
        Self {
            retries: DEFAULT_RETRIES,
            clawhub_base: CLAWHUB_BASE.to_owned(),
            skillhub_base: SKILLHUB_BASE.to_owned(),
            sleep: None,
        }
    }
}

impl std::fmt::Debug for ThirdPartyOptions {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ThirdPartyOptions")
            .field("retries", &self.retries)
            .field("clawhub_base", &self.clawhub_base)
            .field("skillhub_base", &self.skillhub_base)
            .field("sleep", &self.sleep.is_some())
            .finish()
    }
}

/// `list` 的入参（路由解析 query 后组装）。
#[derive(Debug, Clone, Default)]
pub struct ListOptions {
    /// 原始值；内部 `trim() || undefined`。
    pub query: Option<String>,
    pub source: Option<Source>,
    pub refresh: bool,
    /// 上一次响应的 `nextCursors`；缺省取各源第一页。
    pub cursors: HashMap<Source, String>,
}

/// `list` 的产物。键序在 `to_response` 里固定成 `items / sources / icons / nextCursors`。
#[derive(Debug, Clone, Default)]
pub struct ListResult {
    pub entries: Vec<Value>,
    pub sources: Map<String, Value>,
    pub icons: Map<String, Value>,
    pub next_cursors: Map<String, Value>,
}

impl ListResult {
    /// 路由的响应体。
    pub fn to_response(&self) -> Value {
        let mut out = Map::new();
        out.insert("items".to_owned(), Value::Array(self.entries.clone()));
        out.insert("sources".to_owned(), Value::Object(self.sources.clone()));
        out.insert("icons".to_owned(), Value::Object(self.icons.clone()));
        out.insert(
            "nextCursors".to_owned(),
            Value::Object(self.next_cursors.clone()),
        );
        Value::Object(out)
    }
}

/// 一个上游的一页。
#[derive(Debug, Clone, Default)]
struct ProviderPage {
    items: Vec<Value>,
    next_cursor: Option<String>,
}

/// 详情读路径的产物（`files` 只给安装用，这里不保留）。
struct ProviderDetail {
    item: Value,
    body: Option<String>,
}

// ---------------------------------------------------------------------------
// 源
// ---------------------------------------------------------------------------

/// 第三方市场源：ClawHub + SkillHub 双源聚合。
///
/// 与 Node 的差异只有一处：Node 用 `Promise.all` 并发跑两个源，`entries` / `nextCursors` /
/// `icons` 的插入序因此取决于**谁先完成**；这里按 `wanted` 顺序串行，顺序固定。
/// 契约用例用桩响应把 ClawHub 钉在先完成的位置上。
pub struct ThirdPartySource {
    transport: Arc<dyn net::Transport>,
    options: ThirdPartyOptions,
    /// 列表/搜索缓存（仅第一页）：key = `${source}|${query}`。
    list_cache: Mutex<HashMap<String, (ProviderPage, u64)>>,
    /// 图标 dataUrl 缓存：key = 远端直链。
    icon_cache: Mutex<HashMap<String, String>>,
    /// ClawHub slug 跨 owner 不唯一：409 时记住第一个 owner。
    owner_cache: Mutex<HashMap<String, String>>,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as u64)
}

impl ThirdPartySource {
    pub fn new(transport: Arc<dyn net::Transport>, options: ThirdPartyOptions) -> Self {
        Self {
            transport,
            options,
            list_cache: Mutex::new(HashMap::new()),
            icon_cache: Mutex::new(HashMap::new()),
            owner_cache: Mutex::new(HashMap::new()),
        }
    }

    /// 生产配置：默认源地址、`retries = 3`、直连。
    pub fn with_transport(transport: Arc<dyn net::Transport>) -> Self {
        Self::new(transport, ThirdPartyOptions::default())
    }

    // ---- 传输 ---------------------------------------------------------------

    async fn sleep_ms(&self, delay_ms: u64) {
        match &self.options.sleep {
            Some(sleep) => sleep(delay_ms).await,
            None => tokio::time::sleep(Duration::from_millis(delay_ms)).await,
        }
    }

    /// 发一个 GET，拿到响应头；15s 预算从这一刻起算（`AbortSignal.timeout` 覆盖头与正文）。
    async fn send(&self, url: &str) -> Result<(net::HttpResponse, tokio::time::Instant), String> {
        let deadline = tokio::time::Instant::now() + Duration::from_millis(FETCH_TIMEOUT_MS);
        let request = net::HttpRequest {
            method: "GET".to_owned(),
            url: url.to_owned(),
            headers: Vec::new(),
            body: Vec::new(),
        };
        match tokio::time::timeout_at(deadline, self.transport.send(request)).await {
            Ok(Ok(response)) => Ok((response, deadline)),
            Ok(Err(error)) => Err(error.to_string()),
            Err(_) => Err(TIMEOUT_MESSAGE.to_owned()),
        }
    }

    async fn read_body(
        body: net::ByteStream,
        deadline: tokio::time::Instant,
    ) -> Result<Vec<u8>, String> {
        async fn drain(mut body: net::ByteStream) -> Result<Vec<u8>, String> {
            let mut bytes = Vec::new();
            while let Some(chunk) = body.next().await {
                bytes.extend_from_slice(&chunk.map_err(|error| error.to_string())?);
            }
            Ok(bytes)
        }
        match tokio::time::timeout_at(deadline, drain(body)).await {
            Ok(result) => result,
            Err(_) => Err(TIMEOUT_MESSAGE.to_owned()),
        }
    }

    /// 一次尝试：`passThrough` 里的状态码原样把正文交给调用方。
    async fn attempt_text(
        &self,
        url: &str,
        pass_through: &[u16],
    ) -> Result<String, ThirdPartyError> {
        let (response, deadline) = self.send(url).await.map_err(ThirdPartyError::other)?;
        let status = response.status;
        if pass_through.contains(&status) {
            let bytes = Self::read_body(response.body, deadline)
                .await
                .map_err(ThirdPartyError::other)?;
            return Ok(String::from_utf8_lossy(&bytes).into_owned());
        }
        if status == 429 || status >= 500 {
            // 响应体不读（Node 也不读），直接进重试
            return Err(ThirdPartyError::other(format!("upstream {status}: {url}")));
        }
        if !(200..300).contains(&status) {
            return Err(ThirdPartyError::other(format!(
                "upstream request failed ({status}): {url}"
            )));
        }
        let bytes = Self::read_body(response.body, deadline)
            .await
            .map_err(ThirdPartyError::other)?;
        let text = String::from_utf8_lossy(&bytes).into_owned();
        if js::utf16_len(&text) > MAX_FILE_BYTES {
            return Err(ThirdPartyError::marketplace(
                MarketplaceErrorCode::InvalidId,
                format!("third-party file too large: {url}"),
            ));
        }
        Ok(text)
    }

    /// 带限流重试与大小上限的文本下载。
    async fn fetch_text(&self, url: &str, pass_through: &[u16]) -> Result<String, ThirdPartyError> {
        let mut last_error: Option<ThirdPartyError> = None;
        for attempt in 0..=self.options.retries {
            if attempt > 0 {
                self.sleep_ms(u64::from(attempt) * RETRY_DELAY_MS).await;
            }
            match self.attempt_text(url, pass_through).await {
                Ok(text) => return Ok(text),
                Err(error) => {
                    // 只有 MarketplaceError 立刻抛；其它（429 / 5xx / 非 2xx / 传输层）都重试
                    if matches!(error, ThirdPartyError::Marketplace { .. }) {
                        return Err(error);
                    }
                    last_error = Some(error);
                }
            }
        }
        Err(last_error.unwrap_or_else(|| ThirdPartyError::other("fetch failed")))
    }

    async fn fetch_json(&self, url: &str) -> Result<Value, ThirdPartyError> {
        json_parse(&self.fetch_text(url, &[]).await?)
    }

    /// 图标下载 → dataUrl；失败返回 `None`（卡片回落首字母色块），不拖垮列表。
    async fn icon_data_url(&self, url: &str) -> Option<String> {
        if let Some(cached) = self.icon_cache.lock().ok()?.get(url).cloned() {
            return Some(cached);
        }
        let (response, deadline) = self.send(url).await.ok()?;
        if !(200..300).contains(&response.status) {
            return None;
        }
        let headers = response.headers;
        let bytes = Self::read_body(response.body, deadline).await.ok()?;
        if bytes.len() > MAX_ICON_BYTES {
            return None;
        }
        // `response.headers.get("content-type")?.split(";")[0] ?? "image/png"`：
        // 头缺失才回落；头存在但为空串就是空串（`??` 只认 null / undefined）
        let mime = match net::header_value(&headers, "content-type") {
            Some(value) => value.split(';').next().unwrap_or_default().to_owned(),
            None => "image/png".to_owned(),
        };
        let data_url = format!(
            "data:{mime};base64,{}",
            base64::engine::general_purpose::STANDARD.encode(&bytes)
        );
        if let Ok(mut cache) = self.icon_cache.lock() {
            cache.insert(url.to_owned(), data_url.clone());
        }
        Some(data_url)
    }

    // ---- 条目构造 -----------------------------------------------------------

    /// `clawhubItem(id, item)`。
    fn clawhub_item(id: &str, item: &Value) -> Result<Value, ThirdPartyError> {
        let slug = item.get("slug").cloned().unwrap_or(Value::Null);
        let mut out = Map::new();
        out.insert("id".to_owned(), Value::String(id.to_owned()));
        out.insert("type".to_owned(), Value::String("skill".to_owned()));
        out.insert("channel".to_owned(), Value::String("thirdparty".to_owned()));
        out.insert(
            "name".to_owned(),
            match item.get("displayName") {
                Some(value) if truthy(Some(value)) => value.clone(),
                _ => slug.clone(),
            },
        );
        out.insert(
            "description".to_owned(),
            Value::String(collapse_description(item.get("summary"))?),
        );
        out.insert("category".to_owned(), Value::String("第三方".to_owned()));
        out.insert("source".to_owned(), Value::String("clawhub".to_owned()));
        out.insert("upstream".to_owned(), Value::String("clawhub".to_owned()));
        out.insert("slug".to_owned(), slug);
        out.insert(
            "tags".to_owned(),
            match item.get("topics") {
                Some(Value::Array(topics)) => Value::Array(
                    topics
                        .iter()
                        .filter(|topic| topic.is_string())
                        .take(4)
                        .cloned()
                        .collect(),
                ),
                _ => Value::Array(Vec::new()),
            },
        );
        out.insert(
            "version".to_owned(),
            match item
                .get("latestVersion")
                .and_then(|value| value.get("version"))
            {
                None | Some(Value::Null) => Value::String("0.0.0".to_owned()),
                Some(value) => value.clone(),
            },
        );
        out.insert("entry".to_owned(), Value::String(String::new()));
        out.insert("entryKind".to_owned(), Value::String("dir".to_owned()));
        // `item.stats?.downloads !== undefined`：null 也算「有」，原样带出去
        if let Some(downloads) = item.get("stats").and_then(|stats| stats.get("downloads")) {
            out.insert("downloads".to_owned(), downloads.clone());
        }
        if let Some(updated_at) = item.get("updatedAt") {
            out.insert("updatedAt".to_owned(), updated_at.clone());
        }
        Ok(Value::Object(out))
    }

    /// `skillhubItem(id, item)`。
    fn skillhub_item(id: &str, item: &Value) -> Result<Value, ThirdPartyError> {
        let slug = item.get("slug").cloned().unwrap_or(Value::Null);
        let mut out = Map::new();
        out.insert("id".to_owned(), Value::String(id.to_owned()));
        out.insert("type".to_owned(), Value::String("skill".to_owned()));
        out.insert("channel".to_owned(), Value::String("thirdparty".to_owned()));
        out.insert(
            "name".to_owned(),
            // `item.name || item.displayName || item.slug`
            match item.get("name") {
                Some(value) if truthy(Some(value)) => value.clone(),
                _ => match item.get("displayName") {
                    Some(value) if truthy(Some(value)) => value.clone(),
                    _ => slug.clone(),
                },
            },
        );
        let description = ["description_zh", "description", "summary_zh", "summary"]
            .iter()
            .find_map(|key| item.get(*key).filter(|value| truthy(Some(*value))));
        out.insert(
            "description".to_owned(),
            Value::String(collapse_description(description)?),
        );
        out.insert("category".to_owned(), Value::String("第三方".to_owned()));
        out.insert("source".to_owned(), Value::String("skillhub".to_owned()));
        out.insert("upstream".to_owned(), Value::String("skillhub".to_owned()));
        out.insert("slug".to_owned(), slug);
        out.insert("tags".to_owned(), Value::Array(Vec::new()));
        out.insert(
            "version".to_owned(),
            match item.get("version") {
                None | Some(Value::Null) => Value::String("0.0.0".to_owned()),
                Some(value) => value.clone(),
            },
        );
        out.insert("entry".to_owned(), Value::String(String::new()));
        out.insert("entryKind".to_owned(), Value::String("dir".to_owned()));
        if let Some(downloads) = item.get("downloads") {
            out.insert("downloads".to_owned(), downloads.clone());
        }
        if let Some(updated_at) = item.get("updated_at") {
            out.insert("updatedAt".to_owned(), updated_at.clone());
        }
        // `...(item.iconUrl ? { iconUrl: item.iconUrl } : {})`：真值才带
        if let Some(icon_url) = item.get("iconUrl").filter(|value| truthy(Some(value))) {
            out.insert("iconUrl".to_owned(), icon_url.clone());
        }
        Ok(Value::Object(out))
    }

    // ---- ClawHub 读 ---------------------------------------------------------

    /// `clawhubFetchText`：409 AMBIGUOUS_SKILL_SLUG 时取第一个 owner 记住并带 `?owner=` 重试。
    async fn clawhub_fetch_text(
        &self,
        url: &mut Url,
        slug: &str,
    ) -> Result<String, ThirdPartyError> {
        let known_owner = self
            .owner_cache
            .lock()
            .ok()
            .and_then(|cache| cache.get(slug).cloned());
        if let Some(owner) = known_owner {
            if !url.has("owner") {
                url.set("owner", &owner);
            }
        }
        let text = self.fetch_text(&url.to_url(), &[409]).await?;
        let probe = match json_parse(&text) {
            Ok(probe) => probe,
            // 非 JSON 响应（正常正文 / HTML）原样返回
            Err(_) => return Ok(text),
        };
        if probe.get("code").and_then(Value::as_str) != Some("AMBIGUOUS_SKILL_SLUG") {
            return Ok(text);
        }
        let resolved_owner = probe
            .get("matches")
            .and_then(|matches| matches.get(0))
            .and_then(|first| first.get("ownerHandle"))
            .filter(|value| truthy(Some(value)));
        let Some(resolved_owner) = resolved_owner else {
            return Err(ThirdPartyError::other(format!(
                "clawhub ambiguous slug without owner match: {slug}"
            )));
        };
        let resolved_owner = js_string_of(Some(resolved_owner));
        if let Ok(mut cache) = self.owner_cache.lock() {
            cache.insert(slug.to_owned(), resolved_owner.clone());
        }
        url.set("owner", &resolved_owner);
        // 注意：Node 写的是 `return fetchText(...)`（不是 `return await`）——async 函数里
        // `try { return promise } catch {}` **捕获不到**这个 promise 的 rejection，
        // 所以 owner 重试的失败会直接冒出 clawhubFetchText，落进路由的 500。
        self.fetch_text(&url.to_url(), &[]).await
    }

    async fn clawhub_list(
        &self,
        query: Option<&str>,
        cursor: Option<&str>,
    ) -> Result<ProviderPage, ThirdPartyError> {
        if let Some(query) = query {
            let mut url = Url::new(format!("{}/api/v1/search", self.options.clawhub_base));
            url.set("q", query);
            let data = self.fetch_json(&url.to_url()).await?;
            let empty = Vec::new();
            let results = match data.get("results") {
                None | Some(Value::Null) => &empty,
                Some(Value::Array(items)) => items,
                Some(_) => {
                    return Err(ThirdPartyError::other(
                        "(intermediate value).filter is not a function",
                    ));
                }
            };
            // search 聚合了外部注册表，只能用 ClawHub 自己的 detail / file 端点，先过滤
            let native = results.iter().filter(|result| clawhub_native(result));
            let mut items = Vec::new();
            for result in native.take(PAGE_SIZE) {
                let slug = result.get("slug").cloned().unwrap_or(Value::Null);
                // 搜索结果被重组成 ClawhubListItem 形状：topics / latestVersion 都缺省
                let mut synthesized = Map::new();
                synthesized.insert("slug".to_owned(), slug.clone());
                if let Some(value) = result.get("displayName") {
                    synthesized.insert("displayName".to_owned(), value.clone());
                }
                if let Some(value) = result.get("summary") {
                    synthesized.insert("summary".to_owned(), value.clone());
                }
                if let Some(value) = result.get("downloads") {
                    let mut stats = Map::new();
                    stats.insert("downloads".to_owned(), value.clone());
                    synthesized.insert("stats".to_owned(), Value::Object(stats));
                }
                if let Some(value) = result.get("updatedAt") {
                    synthesized.insert("updatedAt".to_owned(), value.clone());
                }
                let id = format!("clawhub-{}", js_string_of(Some(&slug)));
                items.push(Self::clawhub_item(&id, &Value::Object(synthesized))?);
            }
            return Ok(ProviderPage {
                items,
                next_cursor: None,
            });
        }

        let mut url = Url::new(format!("{}/api/v1/skills", self.options.clawhub_base));
        url.set("limit", &PAGE_SIZE.to_string());
        url.set("sort", "downloads");
        if let Some(cursor) = cursor.filter(|cursor| !cursor.is_empty()) {
            url.set("cursor", cursor);
        }
        let data = self.fetch_json(&url.to_url()).await?;
        let empty = Vec::new();
        let list = match data.get("items") {
            None | Some(Value::Null) => &empty,
            Some(Value::Array(items)) => items,
            Some(_) => {
                return Err(ThirdPartyError::other(
                    "(intermediate value).filter is not a function",
                ));
            }
        };
        let mut items = Vec::new();
        for item in list.iter().filter(|item| truthy(item.get("slug"))) {
            let id = format!("clawhub-{}", js_string_of(item.get("slug")));
            items.push(Self::clawhub_item(&id, item)?);
        }
        let next_cursor = data
            .get("nextCursor")
            .filter(|value| truthy(Some(*value)))
            .map(|value| js_string_of(Some(value)));
        Ok(ProviderPage { items, next_cursor })
    }

    async fn clawhub_detail(&self, slug: &str) -> Result<ProviderDetail, ThirdPartyError> {
        let mut url = Url::new(format!(
            "{}/api/v1/skills/{}",
            self.options.clawhub_base,
            encode_uri_component(slug)
        ));
        let text = self.clawhub_fetch_text(&mut url, slug).await?;
        let data = json_parse(&text)?;
        let skill = read_property(&data, "skill")?.cloned();
        let has_slug = skill
            .as_ref()
            .and_then(|skill| skill.get("slug"))
            .is_some_and(|value| truthy(Some(value)));
        if !has_slug {
            return Err(ThirdPartyError::marketplace(
                MarketplaceErrorCode::NotFound,
                format!("clawhub skill not found: {slug}"),
            ));
        }
        let skill = skill.unwrap_or(Value::Null);
        let item = Self::clawhub_item(&format!("clawhub-{slug}"), &skill)?;
        let version = data
            .get("latestVersion")
            .and_then(|value| value.get("version"))
            .filter(|value| truthy(Some(*value)))
            .cloned()
            .or_else(|| {
                skill
                    .get("latestVersion")
                    .and_then(|value| value.get("version"))
                    .filter(|value| truthy(Some(*value)))
                    .cloned()
            });
        if let Some(version) = version {
            // 文件清单尽力而为（只给安装用）；失败不影响读路径
            let mut version_url = Url::new(format!(
                "{}/api/v1/skills/{}/versions/{}",
                self.options.clawhub_base,
                encode_uri_component(slug),
                encode_uri_component(&js_string_of(Some(&version)))
            ));
            if let Ok(text) = self.clawhub_fetch_text(&mut version_url, slug).await {
                let _ = json_parse(&text);
            }
        }
        // ClawHub 的 description 就是 SKILL.md 全文（含 frontmatter）
        let body = match skill
            .get("description")
            .filter(|value| truthy(Some(*value)))
        {
            None => None,
            Some(Value::String(raw)) if raw.is_empty() => None,
            Some(Value::String(raw)) => Some(skill_body(raw)),
            Some(_) => {
                return Err(ThirdPartyError::other("raw.replace is not a function"));
            }
        };
        Ok(ProviderDetail { item, body })
    }

    // ---- SkillHub 读 --------------------------------------------------------

    async fn skillhub_list(
        &self,
        query: Option<&str>,
        cursor: Option<&str>,
    ) -> Result<ProviderPage, ThirdPartyError> {
        // SkillHub 游标 = 页码字符串：`Math.max(1, Number.parseInt(cursor ?? "1", 10) || 1)`
        let parsed = js_parse_int(cursor.unwrap_or("1"));
        let page = if parsed.is_nan() || parsed == 0.0 {
            1.0
        } else {
            parsed
        }
        .max(1.0);
        let mut url = Url::new(format!("{}/api/skills", self.options.skillhub_base));
        url.set("page", &js_number_to_string(page));
        url.set("pageSize", &PAGE_SIZE.to_string());
        if let Some(query) = query {
            url.set("keyword", query);
        }
        let envelope = self.fetch_json(&url.to_url()).await?;
        // `envelope.code !== 0` 是**严格**比较：字符串 "0" 不算通过
        let code = read_property(&envelope, "code")?;
        let code_ok = code.is_some_and(|code| code.as_f64() == Some(0.0));
        let skills = read_property(&envelope, "data")?.and_then(|data| data.get("skills"));
        if !code_ok || !matches!(skills, Some(Value::Array(_))) {
            return Err(ThirdPartyError::other(format!(
                "skillhub responded code={}: {}",
                js_string_of(code),
                match envelope.get("message") {
                    Some(message) if truthy(Some(message)) => js_string_of(Some(message)),
                    _ => "bad payload".to_owned(),
                }
            )));
        }
        let Some(Value::Array(skills)) = skills else {
            unreachable!("guarded above");
        };
        let total =
            js_number_of(read_property(&envelope, "data")?.and_then(|data| data.get("total")));
        let mut items = Vec::new();
        for item in skills.iter().filter(|item| truthy(item.get("slug"))) {
            let id = format!("skillhub-{}", js_string_of(item.get("slug")));
            items.push(Self::skillhub_item(&id, item)?);
        }
        Ok(ProviderPage {
            items,
            next_cursor: (page * (PAGE_SIZE as f64) < total)
                .then(|| js_number_to_string(page + 1.0)),
        })
    }

    async fn skillhub_detail(&self, slug: &str) -> Result<ProviderDetail, ThirdPartyError> {
        let url = format!(
            "{}/api/v1/skills/{}",
            self.options.skillhub_base,
            encode_uri_component(slug)
        );
        let data = self.fetch_json(&url).await?;
        let skill = read_property(&data, "skill")?.cloned();
        let has_slug = skill
            .as_ref()
            .and_then(|skill| skill.get("slug"))
            .is_some_and(|value| truthy(Some(value)));
        if !has_slug {
            return Err(ThirdPartyError::marketplace(
                MarketplaceErrorCode::NotFound,
                format!("skillhub skill not found: {slug}"),
            ));
        }
        let skill = skill.unwrap_or(Value::Null);
        let item = Self::skillhub_item(&format!("skillhub-{slug}"), &skill)?;

        let files_url = format!(
            "{}/api/v1/skills/{}/files",
            self.options.skillhub_base,
            encode_uri_component(slug)
        );
        // `try { files = filesData.files ?? [] } catch {}`：整个取清单的失败都被吞掉
        let files: Vec<Value> = match self.fetch_json(&files_url).await {
            Ok(files_data) => match read_property(&files_data, "files") {
                Ok(Some(Value::Array(files))) => files.clone(),
                Ok(None) | Ok(Some(Value::Null)) | Err(_) => Vec::new(),
                // 不是数组：`files.some(...)` 在 try 之外，TypeError 会冒到路由
                Ok(Some(_)) => {
                    return Err(ThirdPartyError::other("files.some is not a function"));
                }
            },
            Err(_) => Vec::new(),
        };
        let mut has_skill_md = false;
        for file in &files {
            let path = read_property(file, "path")?;
            if path.and_then(Value::as_str) == Some("SKILL.md") {
                has_skill_md = true;
            }
        }
        let mut body = None;
        if has_skill_md {
            let mut file_url = Url::new(format!(
                "{}/api/v1/skills/{}/file",
                self.options.skillhub_base,
                encode_uri_component(slug)
            ));
            file_url.set("path", "SKILL.md");
            // 正文尽力而为；列表摘要兜底
            if let Ok(text) = self.fetch_text(&file_url.to_url(), &[]).await {
                body = Some(skill_body(&text));
            }
        }
        Ok(ProviderDetail { item, body })
    }

    // ---- 公共操作 -----------------------------------------------------------

    async fn page(
        &self,
        source: Source,
        query: Option<&str>,
        cursor: Option<&str>,
    ) -> Result<ProviderPage, ThirdPartyError> {
        match source {
            Source::Clawhub => self.clawhub_list(query, cursor).await,
            Source::Skillhub => self.skillhub_list(query, cursor).await,
        }
    }

    /// 双源列表/搜索：单源失败降级为 `failed` 标记；首页缓存，翻页游标由调用方回传。
    pub async fn list(
        &self,
        home_dir: &Path,
        options: &ListOptions,
    ) -> Result<ListResult, ThirdPartyError> {
        let query = options
            .query
            .as_deref()
            .map(js::trim_js)
            .filter(|query| !query.is_empty());
        let wanted: Vec<Source> = match options.source {
            Some(source) => vec![source],
            None => vec![Source::Clawhub, Source::Skillhub],
        };

        let mut entries: Vec<Value> = Vec::new();
        let mut sources = Map::new();
        sources.insert("clawhub".to_owned(), Value::String("ok".to_owned()));
        sources.insert("skillhub".to_owned(), Value::String("ok".to_owned()));
        let mut next_cursors = Map::new();
        let mut seen: HashSet<String> = HashSet::new();

        for source in &wanted {
            let cursor = options.cursors.get(source).map(String::as_str);
            let cache_key = format!("{}|{}", source.as_str(), query.unwrap_or(""));
            let page = if cursor.is_some_and(|cursor| !cursor.is_empty()) || options.refresh {
                // 翻页是显式用户动作，不缓存；首页才走 10 分钟缓存
                self.page(*source, query, cursor).await
            } else {
                let cached = self
                    .list_cache
                    .lock()
                    .ok()
                    .and_then(|cache| cache.get(&cache_key).cloned());
                match cached {
                    Some((page, at)) if now_ms().saturating_sub(at) < CACHE_TTL_MS => Ok(page),
                    _ => {
                        let fetched = self.page(*source, query, cursor).await;
                        if let Ok(page) = &fetched {
                            if let Ok(mut cache) = self.list_cache.lock() {
                                cache.insert(cache_key, (page.clone(), now_ms()));
                            }
                        }
                        fetched
                    }
                }
            };
            match page {
                Ok(page) => {
                    sources.insert(source.as_str().to_owned(), Value::String("ok".to_owned()));
                    if let Some(next) = page.next_cursor {
                        next_cursors.insert(source.as_str().to_owned(), Value::String(next));
                    }
                    for item in page.items {
                        let id = js_string_of(item.get("id"));
                        if seen.insert(id) {
                            entries.push(item);
                        }
                    }
                }
                Err(_) => {
                    sources.insert(
                        source.as_str().to_owned(),
                        Value::String("failed".to_owned()),
                    );
                }
            }
        }

        let all_failed = wanted.iter().all(|source| {
            sources
                .get(source.as_str())
                .and_then(Value::as_str)
                .is_some_and(|state| state == "failed")
        });
        if seen.is_empty() && all_failed {
            return Err(ThirdPartyError::marketplace(
                MarketplaceErrorCode::NotFound,
                "all third-party sources failed: clawhub and skillhub are unreachable",
            ));
        }

        // 图标下载不拖垮列表：单张失败就是 null，卡片回落首字母色块
        let mut icons = Map::new();
        let icon_targets: Vec<(String, String)> = entries
            .iter()
            .filter_map(|item| {
                let url = item.get("iconUrl")?;
                truthy(Some(url)).then(|| (js_string_of(item.get("id")), js_string_of(Some(url))))
            })
            .collect();
        for (id, url) in icon_targets {
            if let Some(data_url) = self.icon_data_url(&url).await {
                icons.insert(format!("skill:{id}"), Value::String(data_url));
            }
        }

        let mut annotated: Vec<Value> = entries
            .into_iter()
            .map(|item| {
                let id = js_string_of(item.get("id"));
                let installed = is_installed(&id, home_dir);
                let mut object = item.as_object().cloned().unwrap_or_default();
                // `{ ...item, installed }`：`installed` 是新键，追加在末尾
                object.insert("installed".to_owned(), Value::Bool(installed));
                Value::Object(object)
            })
            .collect();

        // 下载量优先，其次名称（`localeCompare`，见模块文档的已知偏差）
        let collator = Collator::try_new(en_collator_preferences(), CollatorOptions::default())
            .expect("the baked en collator is always constructible");
        annotated.sort_by(|left, right| {
            let difference =
                js_number_of(right.get("downloads")) - js_number_of(left.get("downloads"));
            if difference.is_nan() || difference == 0.0 {
                collator.compare(
                    &js_string_of(left.get("name")),
                    &js_string_of(right.get("name")),
                )
            } else if difference > 0.0 {
                std::cmp::Ordering::Greater
            } else {
                std::cmp::Ordering::Less
            }
        });

        Ok(ListResult {
            entries: annotated,
            sources,
            icons,
            next_cursors,
        })
    }

    /// 详情：ClawHub 的 description 即 SKILL.md；SkillHub 单独拉 SKILL.md。
    pub async fn detail(&self, id: &str, home_dir: &Path) -> Result<Value, ThirdPartyError> {
        let (source, slug) = assert_safe_id(id)?;
        let result = match source {
            Source::Clawhub => self.clawhub_detail(&slug).await?,
            Source::Skillhub => self.skillhub_detail(&slug).await?,
        };
        let installed = is_installed(id, home_dir);
        let mut item = result.item.as_object().cloned().unwrap_or_default();
        // `{ ...result.item, id, installed }`：`id` 已存在 → 原位换值；`installed` 追加
        item.insert("id".to_owned(), Value::String(id.to_owned()));
        item.insert("installed".to_owned(), Value::Bool(installed));
        let mut out = Map::new();
        out.insert("item".to_owned(), Value::Object(item));
        if let Some(body) = result.body.filter(|body| !body.is_empty()) {
            out.insert("detail".to_owned(), Value::String(body));
        }
        Ok(Value::Object(out))
    }
}

// ---------------------------------------------------------------------------
// 纯函数
// ---------------------------------------------------------------------------

/// `data.skill` 这类属性读取：`data` 为 null 时 V8 抛 TypeError（文案可复刻），
/// 其它原始值读属性得 `undefined`。
fn read_property<'a>(value: &'a Value, key: &str) -> Result<Option<&'a Value>, ThirdPartyError> {
    match value {
        Value::Null => Err(ThirdPartyError::other(format!(
            "Cannot read properties of null (reading '{key}')"
        ))),
        Value::Object(map) => Ok(map.get(key)),
        _ => Ok(None),
    }
}

/// 搜索结果是不是 ClawHub 原生条目（外部注册表聚合结果必须滤掉）。
fn clawhub_native(result: &Value) -> bool {
    let Some(object) = result.as_object() else {
        return false;
    };
    if !truthy(object.get("slug")) {
        return false;
    }
    match object.get("source") {
        None => {}
        Some(value) if value.as_str() == Some("clawhub") => {}
        Some(_) => return false,
    }
    match object
        .get("install")
        .and_then(|install| install.get("kind"))
    {
        None => {}
        Some(value) if value.as_str() == Some("clawhub") => {}
        Some(_) => return false,
    }
    true
}

/// `(value || "").replace(/\s+/g, " ").trim().slice(0, 240)`。
fn collapse_description(value: Option<&Value>) -> Result<String, ThirdPartyError> {
    let raw = match value {
        Some(value) if truthy(Some(value)) => match value.as_str() {
            Some(text) => text,
            None => {
                return Err(ThirdPartyError::other(
                    "(intermediate value).replace is not a function",
                ));
            }
        },
        _ => "",
    };
    let mut collapsed = String::with_capacity(raw.len());
    let mut pending_space = false;
    for character in raw.chars() {
        if js::is_js_space(character) {
            pending_space = true;
            continue;
        }
        // 串首的空白不写（`.trim()` 会去掉），串中 / 串尾的空白压成一个空格
        if pending_space && !collapsed.is_empty() {
            collapsed.push(' ');
        }
        pending_space = false;
        collapsed.push(character);
    }
    let trimmed = js::trim_js(&collapsed);
    Ok(utf16_prefix(trimmed, 240).to_owned())
}

/// 与官方/社区同构的 SKILL.md 正文提取（去 frontmatter，60k 截断）。
pub fn skill_body(raw: &str) -> String {
    let normalized = raw.replace("\r\n", "\n");
    // `indexOf("\n---", 4)`：只在开头是 `---\n` 时找闭合符，且从下标 4 起找
    let end = normalized
        .strip_prefix("---\n")
        .and_then(|rest| rest.find("\n---"));
    let body = match end {
        Some(offset) => {
            // `end` 在原文里是 offset + 4，`slice(end + 4)` 从 offset + 8 开始
            let rest = &normalized[offset + 8..];
            let rest = rest.trim_start_matches('\n');
            js::trim_js(rest).to_owned()
        }
        None => js::trim_js(&normalized).to_owned(),
    };
    if js::utf16_len(&body) > DETAIL_MAX_CHARS {
        format!("{}…", utf16_prefix(&body, DETAIL_MAX_CHARS - 1))
    } else {
        body
    }
}

/// `^[a-z0-9][a-z0-9._-]*$`（`i` 标志；`$` 只认串尾，不像 Perl 那样放过结尾换行）。
fn id_pattern_matches(text: &str) -> bool {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphanumeric() => {}
        _ => return false,
    }
    chars.all(|character| character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '-'))
}

/// `assertSafeId`：条目 id 前缀即来源。
pub fn assert_safe_id(id: &str) -> Result<(Source, String), ThirdPartyError> {
    if !id_pattern_matches(id) || id.contains("..") {
        return Err(ThirdPartyError::marketplace(
            MarketplaceErrorCode::InvalidId,
            format!("invalid third-party id: {id}"),
        ));
    }
    // `Object.keys(SOURCE_BY_PREFIX).find(...)`：先 clawhub- 再 skillhub-
    let (prefix, source) = if id.starts_with("clawhub-") {
        ("clawhub-", Source::Clawhub)
    } else if id.starts_with("skillhub-") {
        ("skillhub-", Source::Skillhub)
    } else {
        return Err(ThirdPartyError::marketplace(
            MarketplaceErrorCode::InvalidId,
            format!("third-party id must start with clawhub- or skillhub-: {id}"),
        ));
    };
    let slug = &id[prefix.len()..];
    if slug.is_empty() || !id_pattern_matches(slug) {
        return Err(ThirdPartyError::marketplace(
            MarketplaceErrorCode::InvalidId,
            format!("invalid third-party slug: {slug}"),
        ));
    }
    Ok((source, slug.to_owned()))
}

/// `fs.stat(<home>/.meowcode/skills/<id>)` 成功即已安装（跟着符号链接走）。
fn is_installed(id: &str, home_dir: &Path) -> bool {
    std::fs::metadata(home_dir.join(".meowcode").join("skills").join(id)).is_ok()
}

/// `new Intl.Collator("en")` 的默认选项：三级、`ignorePunctuation: false`、
/// `numeric: false`、`caseFirst: "false"`（en 是小写在前）。
fn en_collator_preferences() -> CollatorPreferences {
    let mut preferences = CollatorPreferences::from(&locale!("en"));
    preferences.case_first = Some(CollationCaseFirst::False);
    preferences.numeric_ordering = Some(CollationNumericOrdering::False);
    preferences
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // ---- URL / 编码 ----

    #[test]
    fn search_params_serialize_like_url_search_params() {
        let mut url = Url::new("https://clawhub.ai/api/v1/skills");
        url.set("limit", "50");
        url.set("sort", "downloads");
        url.set("cursor", "a b+c/中");
        assert_eq!(
            url.to_url(),
            "https://clawhub.ai/api/v1/skills?limit=50&sort=downloads&cursor=a+b%2Bc%2F%E4%B8%AD"
        );
        // 同名替换保持原位
        url.set("limit", "10");
        assert_eq!(
            url.to_url(),
            "https://clawhub.ai/api/v1/skills?limit=10&sort=downloads&cursor=a+b%2Bc%2F%E4%B8%AD"
        );
        assert!(url.has("sort"));
        assert!(!url.has("owner"));
    }

    #[test]
    fn encode_uri_component_keeps_the_unreserved_set() {
        assert_eq!(
            encode_uri_component("a-b_c.d~e!f*g'h(i)j"),
            "a-b_c.d~e!f*g'h(i)j"
        );
        assert_eq!(encode_uri_component("a b/c"), "a%20b%2Fc");
    }

    // ---- JS 数值 ----

    #[test]
    fn parse_int_follows_javascript() {
        assert_eq!(js_parse_int("1"), 1.0);
        assert_eq!(js_parse_int(" 42 "), 42.0);
        assert_eq!(js_parse_int("12abc"), 12.0);
        assert_eq!(js_parse_int("0"), 0.0);
        assert!(js_parse_int("abc").is_nan());
        assert!(js_parse_int("").is_nan());
        assert_eq!(js_parse_int("-5"), -5.0);
        assert_eq!(js_parse_int("+7"), 7.0);
        assert_eq!(js_parse_int("1e3"), 1.0);
    }

    #[test]
    fn number_to_string_matches_javascript() {
        assert_eq!(js_number_to_string(2.0), "2");
        assert_eq!(js_number_to_string(0.0), "0");
        assert_eq!(js_number_to_string(-0.0), "0");
        assert_eq!(js_number_to_string(1e21), "1e+21");
        assert_eq!(js_number_to_string(f64::NAN), "NaN");
    }

    #[test]
    fn number_of_handles_the_nullish_coalescing() {
        assert_eq!(js_number_of(None), 0.0);
        assert_eq!(js_number_of(Some(&Value::Null)), 0.0);
        assert_eq!(js_number_of(Some(&json!(12))), 12.0);
        assert_eq!(js_number_of(Some(&json!("7"))), 7.0);
        assert!(js_number_of(Some(&json!("x"))).is_nan());
        assert!(js_number_of(Some(&json!({}))).is_nan());
    }

    // ---- 截断 ----

    #[test]
    fn utf16_prefix_counts_code_units() {
        assert_eq!(utf16_prefix("abcdef", 3), "abc");
        assert_eq!(utf16_prefix("中文", 1), "中");
        // 代理对：JS 的 `slice(0, 2)` 会留下孤立代理，Rust 存不下——整字保留（已知偏差）
        assert_eq!(utf16_prefix("a😀b", 2), "a");
        assert_eq!(utf16_prefix("a😀b", 3), "a😀");
    }

    #[test]
    fn descriptions_collapse_whitespace_and_cap_at_240_units() {
        assert_eq!(
            collapse_description(Some(&json!("  a \n\t b  "))).unwrap(),
            "a b"
        );
        assert_eq!(collapse_description(None).unwrap(), "");
        let long = "x".repeat(300);
        assert_eq!(collapse_description(Some(&json!(long))).unwrap().len(), 240);
    }

    // ---- SKILL.md 正文 ----

    #[test]
    fn skill_body_strips_frontmatter_like_node() {
        assert_eq!(skill_body("---\nname: a\n---\n# Body"), "# Body");
        assert_eq!(skill_body("---\r\nname: a\r\n---\r\n\r\n正文\r\n"), "正文");
        // 没有闭合符：`indexOf("\n---", 4)` 找不到 → 整段 trim
        assert_eq!(skill_body("---\nname: a"), "---\nname: a");
        assert_eq!(skill_body("---\n---\nbody"), "---\n---\nbody");
        assert_eq!(skill_body("  plain  "), "plain");
        // 闭合符后的多个换行都被吃掉
        assert_eq!(skill_body("---\na\n---\n\n\n# B"), "# B");
    }

    #[test]
    fn skill_body_truncates_at_60k_units() {
        let body = "x".repeat(DETAIL_MAX_CHARS + 10);
        let rendered = skill_body(&body);
        assert_eq!(js::utf16_len(&rendered), DETAIL_MAX_CHARS);
        assert!(rendered.ends_with('…'));
    }

    // ---- id 校验 ----

    #[test]
    fn ids_must_carry_a_source_prefix() {
        assert_eq!(
            assert_safe_id("clawhub-alpha").unwrap(),
            (Source::Clawhub, "alpha".to_owned())
        );
        assert_eq!(
            assert_safe_id("skillhub-Beta_1.0").unwrap(),
            (Source::Skillhub, "Beta_1.0".to_owned())
        );
        for bad in [
            "evil-skill",
            "clawhub-",
            "clawhub-..x",
            "-clawhub-a",
            "clawhub-a\n",
            "",
        ] {
            let error = assert_safe_id(bad).unwrap_err();
            assert!(
                matches!(
                    error,
                    ThirdPartyError::Marketplace {
                        code: MarketplaceErrorCode::InvalidId,
                        ..
                    }
                ),
                "{bad} should be invalid_id, got {error:?}"
            );
        }
        assert_eq!(
            assert_safe_id("evil-skill").unwrap_err().message(),
            "third-party id must start with clawhub- or skillhub-: evil-skill"
        );
        assert_eq!(
            assert_safe_id("clawhub-").unwrap_err().message(),
            "invalid third-party slug: "
        );
    }

    // ---- 条目形状（键序是契约） ----

    #[test]
    fn clawhub_items_keep_the_node_key_order() {
        let item = ThirdPartySource::clawhub_item(
            "clawhub-alpha",
            &json!({
                "slug": "alpha",
                "displayName": "Alpha",
                "summary": "  Alpha  skill\nsummary ",
                "topics": ["dev", 5, "tools", "x", "y"],
                "stats": { "downloads": 100 },
                "updatedAt": 1_700_000_000,
                "latestVersion": { "version": "1.0.0" }
            }),
        )
        .unwrap();
        assert_eq!(
            serde_json::to_string(&item).unwrap(),
            r#"{"id":"clawhub-alpha","type":"skill","channel":"thirdparty","name":"Alpha","description":"Alpha skill summary","category":"第三方","source":"clawhub","upstream":"clawhub","slug":"alpha","tags":["dev","tools","x","y"],"version":"1.0.0","entry":"","entryKind":"dir","downloads":100,"updatedAt":1700000000}"#
        );
    }

    #[test]
    fn skillhub_items_omit_absent_optionals() {
        let item = ThirdPartySource::skillhub_item(
            "skillhub-beta",
            &json!({ "slug": "beta", "summary": "s", "iconUrl": "" }),
        )
        .unwrap();
        assert_eq!(
            serde_json::to_string(&item).unwrap(),
            r#"{"id":"skillhub-beta","type":"skill","channel":"thirdparty","name":"beta","description":"s","category":"第三方","source":"skillhub","upstream":"skillhub","slug":"beta","tags":[],"version":"0.0.0","entry":"","entryKind":"dir"}"#
        );
    }

    #[test]
    fn null_downloads_are_kept_but_absent_ones_are_dropped() {
        let kept = ThirdPartySource::clawhub_item(
            "clawhub-a",
            &json!({ "slug": "a", "stats": { "downloads": null } }),
        )
        .unwrap();
        assert_eq!(kept.get("downloads"), Some(&Value::Null));
        let dropped =
            ThirdPartySource::clawhub_item("clawhub-a", &json!({ "slug": "a", "stats": {} }))
                .unwrap();
        assert_eq!(dropped.get("downloads"), None);
    }

    // ---- 排序 ----

    /// 纯 ASCII 名字上，ICU4X 的 `en` 与 Node 的**默认 locale**（本机是 zh-CN）一致。
    #[test]
    fn the_collator_agrees_with_node_on_ascii_names() {
        let names = [
            "a_b", "a-b", "a b", "a.b", "a1", "a10", "a2", "ab", "A", "a", "alpha", "Alpha",
            "ALPHA", "beta", "_leading", "-leading", "~tilde", "0", "9", "z", "Z", "Zebra",
            "zebra", "aB", "Ab", "skill-01", "skill_02", "skill 03", "x1", "x10", "x2",
        ];
        let script = r#"
            const names = JSON.parse(process.argv[1]);
            const sorted = [...names].sort((a, b) => a.localeCompare(b));
            process.stdout.write(JSON.stringify(sorted));
        "#;
        let output = std::process::Command::new("node")
            .arg("-e")
            .arg(script)
            .arg(serde_json::to_string(&names[..]).unwrap())
            .output()
            .expect("node is part of this repository's toolchain");
        assert!(output.status.success(), "node failed: {output:?}");
        let theirs: Vec<String> = serde_json::from_slice(&output.stdout).unwrap();

        let collator = Collator::try_new(en_collator_preferences(), CollatorOptions::default())
            .expect("baked data");
        let mut ours = names.map(ToOwned::to_owned).to_vec();
        ours.sort_by(|left, right| collator.compare(left, right));
        assert_eq!(ours, theirs);
    }

    // ---- JSON 报错文案 ----

    #[test]
    fn json_errors_use_the_v8_wording() {
        assert_eq!(
            json_parse("").unwrap_err().message(),
            "Unexpected end of JSON input"
        );
        assert_eq!(
            json_parse("abc").unwrap_err().message(),
            "Unexpected token 'a', \"abc\" is not valid JSON"
        );
        assert_eq!(
            json_parse("<html>404</html>").unwrap_err().message(),
            "Unexpected token '<', \"<html>404</html>\" is not valid JSON"
        );
    }
}
