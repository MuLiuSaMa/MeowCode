//! `web_search` / `web_fetch` 的生产后端（↔ `src/agent/web-search.ts`、`src/agent/web-fetch.ts`）。
//!
//! `meow-tool-misc::web` 只落纯逻辑：后端选择、请求体拼装、响应解析、URL 与私网守卫、
//! 结果格式化、错误文案。这一层补两样它刻意留给调用方的东西：
//!
//! 1. **网络层**：把 `WebSearchFn` / `WebFetchFn` 真正实现出来（三家搜索后端 + DeepSeek
//!    Fetch + 本地匿名 HTTP），全部走 [`meow_providers::net`] 这一套客户端与请求头；
//! 2. **HTML→Markdown**：Node 用 turndown + GFM 插件，Rust 工作区没有等价库，这里是手写的
//!    最小实现（规则见 [`html_to_markdown`]）。
//!
//! # 线程模型
//!
//! `ToolRunner::execute` 是同步的，而回合跑在 `session_actor` 的 current-thread runtime 上
//! ——在那个线程里 `block_on` 会死锁。所以 HTTP 全部放在一条**专用线程**上（自己的
//! current-thread runtime + 共享 `Client` 缓存），调用方投递命令并同步等回执；与
//! [`crate::mcp_tools`] 同一套办法。
//!
//! # 注入点
//!
//! [`search_fn`] / [`fetch_fn`] 返回的是 `Arc<dyn Fn + Send + Sync>`（`MiscTools::with_web` 的入参）：
//!
//! ```ignore
//! let misc = MiscTools::new(workspace, home, read_only)
//!     .with_web(crate::web_tools::search_fn(), crate::web_tools::fetch_fn());
//! ```
//!
//! `None` 的语义与 Node 一致：没有可用后端时**不注入**，工具层回
//! `Web search is not available for the current model.` / `Web fetch is not available.`
//! （而不是让闭包自己编一句）。`search_available()` / `fetch_available()` 给工具目录用
//! （Node 的 `webSearchSupported()` 决定 `web_search` 是否出现在工具表里）。
//!
//! # 与 Node 的偏差（都已尽量收窄）
//!
//! - **传输层错误文案**：Node 抛 undici 的 `TypeError: fetch failed`，这里抛 reqwest/hyper
//!   的原文（同样是 `{ output, ok: false }`，只有 message 不同，且是网络层故障才出现）。
//! - **`statusText`**：reqwest 不暴露 HTTP/1 的原因短语，`detailFromBody` 的 fallback 用
//!   `StatusCode::canonical_reason()`（HTTP/2 下 Node 的 `statusText` 恒为空串）。
//! - **charset**：没有 `encoding_rs` 依赖（`meow-server` 不能加），UTF-8 与
//!   windows-1252/ISO-8859-1 能正确解码；其余 `charset=` 标签按 UTF-8 容错解码
//!   （Node 走 ICU，GBK / Big5 / Shift_JIS 会更准）。
//! - **HTML→Markdown**：手写最小实现，见 [`html_to_markdown`] 的规则表。
//! - **代理**：`PUT /config/proxy` 写 [`RuntimeSettings`] 后下一次请求即生效；`system`
//!   模式仍从 env（`MEOWCODE_PROXY_URL` / `HTTPS_PROXY` / `NO_PROXY`）解析，env 只作启动初值。
//! - **`PUT /config/web-options`**：每次调用读 [`RuntimeSettings::web_options`]，
//!   env（`MEOWCODE_WEB_*`）只作启动初值。
//! - **`ori_question`**：Node 把「最近一条真实用户消息」作为 `originalQuestion` 传给
//!   DeepSeek Search API。注入签名只有 `&str`（查询），所以默认不带；回合层要带的话用
//!   [`search_fn_with_question`]。
//! - **取消**：Node 把回合的 `AbortSignal` 透传给搜索 / 抓取；注入签名没有取消令牌，
//!   这里只有 10s（抓取）/ 60s（搜索响应头）两个超时。

use std::sync::mpsc as std_mpsc;
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use meow_providers::model_request::completion_url;
use meow_providers::net::{
    AuthStyle, ByteStream, Client, Headers, HttpRequest, NetError, Protocol, ReqwestTransport,
    RetryOptions, header_value,
};
use meow_tool_misc::jsutil::{slice_utf16, trim_js, utf16_len};
use meow_tool_misc::web;
use meow_tool_misc::web::{
    DEEPSEEK_FETCH_KEY_ERROR, MAX_BODY_CHARS, MAX_RESPONSE_BYTES, ParsedUrl, WEB_FETCH_TIMEOUT_MS,
    WEB_SEARCH_MAX_RESULTS, WebSearchOptions,
};
// 宿主装配与集成测试不该依赖 meow-tool-misc 的类型路径（集成测试只看得见本 crate 的依赖）。
pub use meow_tool_misc::web::{
    ProviderCredential, WebConfig, WebFetchOutcome, WebSearchBackendId, WebSearchResult, WebSource,
};
use serde_json::Value;
use tokio_stream::StreamExt;

use crate::runtime_settings::RuntimeSettings;

/// `requestJson` 的 `timeoutMs: 60_000`（`web-search.ts:364`）。
const WEB_SEARCH_TIMEOUT_MS: u64 = 60_000;
/// `fetchWebPage` 抓取后的 `MAX_REDIRECTS` 重定向上限（`web-fetch.ts:18`）。
const MAX_REDIRECTS: usize = web::MAX_REDIRECTS;
/// `requestJson` / `fetchViaDeepSeek` 的错误标签。
const SEARCH_LABEL: &str = "Web search";

// ---------------------------------------------------------------------------
// 注入点
// ---------------------------------------------------------------------------

/// `web_search` 的注入类型（与 `MiscTools::with_web` 的 `SearchBackend` 同形）。
pub type SearchFn = Arc<dyn Fn(&str) -> Result<WebSearchResult, String> + Send + Sync>;
/// `web_fetch` 的注入类型。
pub type FetchFn = Arc<dyn Fn(&str) -> Result<WebFetchOutcome, String> + Send + Sync>;

/// 生产路径的搜索实现；`None` = 当前 provider 没有自己的搜索能力（Node 会撤下 web_search）。
///
/// 每次调用本函数读一次当前运行态（provider 与 web 配置）：宿主每回合构造 runner 时调一次，
/// 与 Node 每回合构造一次 `webToolsForTurn` 的口径一致；`PUT /config/web-options` 改的
/// `RuntimeSettings` 因此下一步就生效。网络层用的是进程级共享的那条 worker 线程。
pub fn search_fn() -> Option<SearchFn> {
    search_fn_with_question(None)
}

/// 同 [`search_fn`]，但把 `ori_question` 一起带上（Node 的
/// `this.webConfig.sendOriginalQuestion ? lastUserQuestion(session) : undefined`）。
///
/// `sendOriginalQuestion` 为 false 时参数被忽略——开关的语义在 Node 里是「带不带」，
/// 不是「调用方决定」。
pub fn search_fn_with_question(original_question: Option<&str>) -> Option<SearchFn> {
    let provider = current_provider()?;
    search_fn_for_credential(provider, original_question)
}

/// 给某个会话 / 回合的服务商建搜索闭包（Node 的 `this.activeProvider()` 是每会话的，
/// 不能一律取进程级激活项）。
pub fn search_fn_for(provider: &Value, original_question: Option<&str>) -> Option<SearchFn> {
    search_fn_for_credential(provider_credential(provider), original_question)
}

fn search_fn_for_credential(
    provider: ProviderCredential,
    original_question: Option<&str>,
) -> Option<SearchFn> {
    let config = crate::settings_bridge::web_options(&RuntimeSettings::shared());
    // 注入与否跟 `webToolsForTurn` 一致：带 deepseekApiKey 判定（与工具表用的
    // `webSearchSupported()` 不同，后者不传 key，见 `search_available`）。
    resolve_backend(&provider, &config, &TestOptions::default())?;
    let host = global_host()?;
    let question = if config.send_original_question.unwrap_or(false) {
        original_question.map(str::to_owned)
    } else {
        None
    };
    let tests = TestOptions::default();
    Some(Arc::new(move |query: &str| {
        run_search(host, &provider, &config, &tests, query, question.as_deref())
    }))
}

/// 给某个会话 / 回合的服务商建抓取闭包。
pub fn fetch_fn_for(provider: &Value) -> Option<FetchFn> {
    fetch_fn_for_credential(provider_credential(provider))
}

fn fetch_fn_for_credential(provider: ProviderCredential) -> Option<FetchFn> {
    let config = crate::settings_bridge::web_options(&RuntimeSettings::shared());
    let host = global_host()?;
    let tests = TestOptions::default();
    Some(Arc::new(move |url: &str| {
        run_fetch(host, Some(&provider), &config, &tests, url)
    }))
}

/// 生产路径的抓取实现；`None` = 没有配置 provider。
///
/// Node 的 `webToolsForTurn` 在没有 provider 时返回 `{}`（`fetch` 也不注入），
/// 工具层于是回 `Web fetch is not available.`——这里照抄。
pub fn fetch_fn() -> Option<FetchFn> {
    let provider = current_provider()?;
    fetch_fn_for_credential(provider)
}

/// `AgentRuntime::webSearchSupported()`：工具表要不要出现 `web_search`。
///
/// 注意 Node 这里**不**传 `deepseekApiKey`（`runtime.ts:10202-10207`），所以「当前模型
/// 不是 DeepSeek、但在设置里显式选了 DeepSeek 搜索 + 独立 key」的模型看不到 web_search
/// ——本函数照抄这个行为，注入那边才走 key。
pub fn search_available() -> bool {
    search_available_for(crate::provider_registry::active_provider().as_ref())
}

/// 按指定 provider 判断 `web_search` 是否要出现在工具表里（会话自己记住的模型优先）。
pub fn search_available_for(provider: Option<&Value>) -> bool {
    let Some(provider) = provider.map(provider_credential) else {
        return false;
    };
    let config = crate::settings_bridge::web_options(&RuntimeSettings::shared());
    let kind = config.search_provider.as_deref().unwrap_or("auto");
    web::create_web_search_backend(&provider, kind, "").is_some()
}

/// `webToolsForTurn` 有没有 fetch 注入点：只要配置了 provider 就始终可用（本地 HTTP）。
/// `web_fetch` 走本地 HTTP，与 provider 能力无关：Node 的 `computeTools` 只撤 `web_search`，
/// `web_fetch` 始终在目录里（`runtime.ts:2160`）。没有 provider 时调用照样会失败，
/// 但那是**调用时**的错误，不是目录的裁剪条件。
pub fn fetch_available() -> bool {
    true
}

/// `runtime.activeProvider()`：配置里的激活项被停用时落到第一个启用的，再否则回配置项本身。
///
/// 走进程内 [`crate::provider_registry::active_provider`]：`PUT /config/providers` 热替换后
/// 立刻生效，不再读启动时的 `MEOWCODE_PROVIDER_ID`。
fn current_provider() -> Option<ProviderCredential> {
    crate::provider_registry::active_provider()
        .as_ref()
        .map(provider_credential)
}

/// `ProviderConfig` → [`ProviderCredential`]。字段口径与 `provider_credential_from_value` 相同：
/// 缺省空串、`authStyle` 认四个枚举值、`extraHeaders` 只收字符串值。
fn provider_credential(provider: &Value) -> ProviderCredential {
    let text = |key: &str| {
        provider
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    ProviderCredential {
        base_url: text("baseUrl"),
        api_key: text("apiKey"),
        model: text("model"),
        protocol: provider
            .get("protocol")
            .and_then(Value::as_str)
            .map(str::to_owned),
        auth_style: match provider.get("authStyle").and_then(Value::as_str) {
            Some("none") => Some(AuthStyle::None),
            Some("api-key") => Some(AuthStyle::ApiKey),
            Some("bedrock-api-key") => Some(AuthStyle::BedrockApiKey),
            Some("bearer") => Some(AuthStyle::Bearer),
            _ => None,
        },
        extra_headers: provider
            .get("extraHeaders")
            .and_then(Value::as_object)
            .map(|object| {
                object
                    .iter()
                    .map(|(key, value)| {
                        (key.clone(), value.as_str().unwrap_or_default().to_owned())
                    })
                    .collect()
            }),
    }
}

// ---------------------------------------------------------------------------
// WebTools：显式配置的那一份（测试与未来的热切换都走这里）
// ---------------------------------------------------------------------------

/// 生产路径的 `WebTools`：一个可注入的配置 + 进程级 worker。
///
/// 真正的逻辑都在自由函数 [`run_search`] / [`run_fetch`] 里，这里只做「持有配置」。
pub struct WebTools {
    host: &'static WebHost,
    provider: Option<ProviderCredential>,
    config: WebConfig,
    test_options: TestOptions,
}

impl WebTools {
    /// 建一个独立配置的实例（宿主装配 / 测试）。
    ///
    /// 生产路径请直接用 [`search_fn`] / [`fetch_fn`]（共享进程级 worker，不会每次起线程）。
    pub fn new(provider: Option<ProviderCredential>, config: WebConfig) -> Result<Self, String> {
        let host =
            global_host().ok_or_else(|| "the web transport could not be started".to_owned())?;
        Ok(Self {
            host,
            provider,
            config,
            test_options: TestOptions::default(),
        })
    }

    /// 测试专用开关（私网放行 / 强制后端 / 端点改写 / 抓取超时）。
    #[doc(hidden)]
    pub fn with_test_options(mut self, options: TestOptions) -> Self {
        self.test_options = options;
        self
    }

    /// `createWebSearchBackend(...)` 的结果；`None` = 该模型没有搜索能力。
    pub fn search_available(&self) -> bool {
        let Some(provider) = self.provider.as_ref() else {
            return false;
        };
        resolve_backend(provider, &self.config, &self.test_options).is_some()
    }

    /// 一次搜索（不带 `ori_question`）。
    pub fn search(&self, query: &str) -> Result<WebSearchResult, String> {
        self.search_with_question(query, None)
    }

    /// 一次搜索；`sendOriginalQuestion` 为 false 时 `question` 被忽略。
    pub fn search_with_question(
        &self,
        query: &str,
        question: Option<&str>,
    ) -> Result<WebSearchResult, String> {
        let Some(provider) = self.provider.as_ref() else {
            return Err("Web search is not available for the current model.".to_owned());
        };
        let question = if self.config.send_original_question.unwrap_or(false) {
            question
        } else {
            None
        };
        run_search(
            self.host,
            provider,
            &self.config,
            &self.test_options,
            query,
            question,
        )
    }

    /// 一次抓取（`fetchWebPage(provider, url, signal, kind, deepseekApiKey)`）。
    pub fn fetch(&self, raw_url: &str) -> Result<WebFetchOutcome, String> {
        run_fetch(
            self.host,
            self.provider.as_ref(),
            &self.config,
            &self.test_options,
            raw_url,
        )
    }
}

/// 测试专用：生产路径永远是 [`TestOptions::default`]。
#[doc(hidden)]
#[derive(Debug, Clone, Default)]
pub struct TestOptions {
    /// 放行回环 / 私网目标（Node 的测试用 `vi.stubGlobal("fetch")` 绕开了 DNS，这里的桩
    /// 服务在 127.0.0.1 上，只能显式放行）。
    pub allow_private_hosts: bool,
    /// 跳过 `createWebSearchBackend` 的 host 判定（桩服务不在 api.anthropic.com 上）。
    pub force_search_backend: Option<WebSearchBackendId>,
    /// 把出站 URL 的 origin 换成本地桩（保留 path/query，端点路径因此仍被断言到）。
    pub endpoint_base: Option<String>,
    /// 抓取的总超时（毫秒）；`None` = [`WEB_FETCH_TIMEOUT_MS`]。
    pub fetch_timeout_ms: Option<u64>,
}

// ---------------------------------------------------------------------------
// 搜索
// ---------------------------------------------------------------------------

/// `createWebSearchBackend(provider, kind, deepseekApiKey)`；测试可强制后端。
fn resolve_backend(
    provider: &ProviderCredential,
    config: &WebConfig,
    tests: &TestOptions,
) -> Option<(WebSearchBackendId, ProviderCredential)> {
    if let Some(id) = tests.force_search_backend {
        let credential = match id {
            WebSearchBackendId::DeepSeekSearchApi => {
                web::deepseek_credential(provider, config.deepseek_api_key.as_deref().unwrap_or(""))
                    .unwrap_or_else(|| provider.clone())
            }
            _ => provider.clone(),
        };
        return Some((id, credential));
    }
    let kind = config.search_provider.as_deref().unwrap_or("auto");
    web::create_web_search_backend(
        provider,
        kind,
        config.deepseek_api_key.as_deref().unwrap_or(""),
    )
}

/// 一次搜索：后端选择 → 请求体（`meow-tool-misc::web` 的纯函数）→ 发送 → 解析。
fn run_search(
    host: &WebHost,
    provider: &ProviderCredential,
    config: &WebConfig,
    tests: &TestOptions,
    query: &str,
    original_question: Option<&str>,
) -> Result<WebSearchResult, String> {
    let Some((backend, credential)) = resolve_backend(provider, config, tests) else {
        return Err("Web search is not available for the current model.".to_owned());
    };
    let options = WebSearchOptions {
        max_results: Some(WEB_SEARCH_MAX_RESULTS as u32),
        original_question: original_question.map(str::to_owned),
    };
    match backend {
        WebSearchBackendId::DeepSeekSearchApi => {
            let (url, headers, body) = web::deepseek_search_request(&credential, query, &options);
            let payload = request_json(
                host,
                json_request("POST", &endpoint_url(&url, tests), headers, &body),
            )?;
            Ok(WebSearchResult {
                sources: parse_deepseek_search(&payload, WEB_SEARCH_MAX_RESULTS),
                usage: None,
            })
        }
        WebSearchBackendId::AnthropicNative => {
            // Z.ai / BigModel 的 web_search 工具版本与官方不同（`dynamicFiltering`）。
            let dynamic = web::is_zai_host(&web::host_of(&credential.base_url));
            let (_, headers, body) = web::anthropic_search_request(&credential, query, dynamic);
            // `web.rs` 的 `anthropic_search_request` 返回的是 baseUrl；Node 用
            // `completionUrl(baseUrl, "anthropic-messages")`，端点在这里补。
            let url = completion_url(&credential.base_url, Protocol::AnthropicMessages);
            let payload = request_json(
                host,
                json_request("POST", &endpoint_url(&url, tests), headers, &body),
            )?;
            let sources = web::parse_anthropic_search(&payload, WEB_SEARCH_MAX_RESULTS)?;
            Ok(WebSearchResult {
                sources,
                usage: web::anthropic_usage(&payload),
            })
        }
        WebSearchBackendId::OpenAiNative => {
            let (_, headers, body) = web::openai_search_request(&credential, query);
            let url = completion_url(&credential.base_url, Protocol::OpenAiResponses);
            let payload = request_json(
                host,
                json_request("POST", &endpoint_url(&url, tests), headers, &body),
            )?;
            let sources = web::parse_openai_search(&payload, WEB_SEARCH_MAX_RESULTS)?;
            Ok(WebSearchResult {
                sources,
                usage: web::openai_usage(&payload),
            })
        }
    }
}

/// `deepSeekSearchBackend.search` 的响应解析（`web-search.ts:252-267`）。
///
/// `results` 不是数组按空数组处理；每条只认对象、`url` 非空才收；`date` → `publishedAt`；
/// 最后 `dedupeSources` 按 url 去重并截到 `maxResults`。
fn parse_deepseek_search(payload: &Value, max_results: usize) -> Vec<WebSource> {
    let mut sources = Vec::new();
    if let Some(results) = payload.get("results").and_then(Value::as_array) {
        for item in results {
            let Some(record) = item.as_object() else {
                continue;
            };
            let url = record_text(record.get("url"));
            if url.is_empty() {
                continue;
            }
            sources.push(WebSource {
                url,
                title: non_empty(record_text(record.get("title"))),
                snippet: non_empty(record_text(record.get("snippet"))),
                summary: non_empty(record_text(record.get("summary"))),
                published_at: non_empty(record_text(record.get("date"))),
            });
        }
    }
    web::dedupe_sources(sources, max_results)
}

fn record_text(value: Option<&Value>) -> String {
    value
        .and_then(Value::as_str)
        .map(|text| trim_js(text).to_owned())
        .unwrap_or_default()
}

fn non_empty(text: String) -> Option<String> {
    (!text.is_empty()).then_some(text)
}

/// `requestJson(url, init, label)`（`web-search.ts:359-382`）。
fn request_json(host: &WebHost, request: HttpRequest) -> Result<Value, String> {
    let response = host
        .send(request, true, Deadline::Headers(WEB_SEARCH_TIMEOUT_MS))
        .map_err(search_send_error)?;
    let raw = String::from_utf8_lossy(&response.body).into_owned();
    if !(200..300).contains(&response.status) {
        return Err(web::request_json_error(
            SEARCH_LABEL,
            response.status,
            status_reason(response.status),
            &raw,
        ));
    }
    let parsed: Value =
        serde_json::from_str(&raw).map_err(|_| web::request_json_body_error(SEARCH_LABEL))?;
    if !parsed.is_object() {
        return Err(web::request_json_shape_error(SEARCH_LABEL));
    }
    if let Some(error) = web::request_json_provider_error(SEARCH_LABEL, &parsed) {
        return Err(error);
    }
    Ok(parsed)
}

fn search_send_error(error: SendError) -> String {
    match error {
        SendError::TimedOut => format!(
            "Provider did not respond within {}s.",
            WEB_SEARCH_TIMEOUT_MS / 1_000
        ),
        SendError::Message(message) => message,
    }
}

/// `Response.statusText` 的近似（reqwest 不暴露原因短语）。
fn status_reason(status: u16) -> &'static str {
    axum::http::StatusCode::from_u16(status)
        .ok()
        .and_then(|status| status.canonical_reason())
        .unwrap_or("")
}

// ---------------------------------------------------------------------------
// 抓取
// ---------------------------------------------------------------------------

/// `fetchWebPage(provider, rawUrl, signal, kind, deepseekApiKey)`（`web-fetch.ts:79-136`）。
fn run_fetch(
    host: &WebHost,
    provider: Option<&ProviderCredential>,
    config: &WebConfig,
    tests: &TestOptions,
    raw_url: &str,
) -> Result<WebFetchOutcome, String> {
    // `parseHttpUrl` 在分派之前：长度、scheme、凭据三道门先过。
    let target = web::parse_http_url(raw_url)?;
    let href = absolute_href(raw_url);
    let started = Instant::now();

    let provider_deepseek = provider.is_some_and(|provider| {
        web::is_deepseek_host(&web::host_of(&provider.base_url)) && !provider.api_key.is_empty()
    });
    let override_key = trim_js(config.deepseek_api_key.as_deref().unwrap_or(""));
    let override_deepseek = (!provider_deepseek && provider.is_some() && !override_key.is_empty())
        .then(|| {
            // Node 的 `{ ...provider, baseUrl: "https://api.deepseek.com/v1", apiKey: key,
            // authStyle: undefined, extraHeaders: undefined }`：独立 key 覆盖当前 provider 的。
            let mut credential = provider.cloned().unwrap_or_default();
            credential.base_url = "https://api.deepseek.com/v1".to_owned();
            credential.api_key = override_key.to_owned();
            credential.auth_style = None;
            credential.extra_headers = None;
            credential
        });
    let kind = config.fetch_provider.as_deref().unwrap_or("auto");
    if kind == "deepseek-fetch-api" && !provider_deepseek && override_deepseek.is_none() {
        return Err(DEEPSEEK_FETCH_KEY_ERROR.to_owned());
    }
    if kind == "deepseek-fetch-api" {
        let credential = override_deepseek
            .as_ref()
            .or(provider)
            .ok_or_else(|| DEEPSEEK_FETCH_KEY_ERROR.to_owned())?;
        return fetch_via_deepseek(host, credential, &href, tests, started);
    }
    if kind == "auto"
        && provider_deepseek
        && let Some(provider) = provider
    {
        return fetch_via_deepseek(host, provider, &href, tests, started);
    }
    fetch_via_http(host, &href, &target, tests, started)
}

/// `fetchViaDeepSeek`：POST `{ url }`，返回值直接是 Markdown。
fn fetch_via_deepseek(
    host: &WebHost,
    provider: &ProviderCredential,
    href: &str,
    tests: &TestOptions,
    started: Instant,
) -> Result<WebFetchOutcome, String> {
    let (url, headers, body) = web::deepseek_fetch_request(provider, href);
    let request = json_request("POST", &endpoint_url(&url, tests), headers, &body);
    let remaining = remaining_ms(tests, started)?;
    let response = host
        .send(request, true, Deadline::Whole(remaining))
        .map_err(fetch_send_error)?;
    let raw = String::from_utf8_lossy(&response.body).into_owned();
    if !(200..300).contains(&response.status) {
        return Err(format!(
            "Web fetch failed (HTTP {}): {}",
            response.status,
            web::error_detail(&raw)
        ));
    }
    let payload: Value = serde_json::from_str(&raw)
        .map_err(|_| "Web fetch returned a non-JSON response.".to_owned())?;
    let content = payload
        .as_object()
        .and_then(|record| record.get("content"))
        .and_then(Value::as_str);
    let Some(content) = content else {
        return Err("Web fetch returned no page content.".to_owned());
    };
    // Node 的 `wrapOutput(target.toString(), 200, content, false)`：状态固定写 200。
    Ok(web::wrap_output(href, 200, content, false))
}

/// `fetchViaHttp`：`redirect: "manual"` 的逐跳循环（同源 + 私网守卫 + 5 跳上限）。
fn fetch_via_http(
    host: &WebHost,
    start_href: &str,
    start: &ParsedUrl,
    tests: &TestOptions,
    started: Instant,
) -> Result<WebFetchOutcome, String> {
    let mut current_href = start_href.to_owned();
    let mut current = start.clone();
    for hop in 0..=MAX_REDIRECTS {
        if !tests.allow_private_hosts {
            web::assert_not_private_host(&current)?;
        }
        let request = HttpRequest {
            method: "GET".to_owned(),
            url: current_href.clone(),
            headers: web::local_fetch_headers(),
            body: Vec::new(),
        };
        let remaining = remaining_ms(tests, started)?;
        let response = host
            .send(request, false, Deadline::Whole(remaining))
            .map_err(fetch_send_error)?;

        if web::is_redirect_status(response.status) {
            if hop == MAX_REDIRECTS {
                return Err(format!(
                    "Exceeded the maximum of {MAX_REDIRECTS} redirects."
                ));
            }
            let Some(location) = header_value(&response.headers, "location") else {
                return Err(format!(
                    "Redirect response (HTTP {}) without a Location header.",
                    response.status
                ));
            };
            let next_href = resolve_url_reference(location, &current_href, &current)
                .ok_or_else(|| format!("Invalid URL: {}", trim_js(location)))?;
            let next = web::parse_http_url(&next_href)?;
            if !web::is_same_origin(&next, &current) {
                return Err(format!(
                    "Cross-origin redirect to {} is not followed automatically; call web_fetch on that URL directly.",
                    next.origin
                ));
            }
            current_href = next_href;
            current = next;
            continue;
        }

        if !(200..300).contains(&response.status) {
            return Err(format!("Web fetch failed (HTTP {}).", response.status));
        }
        return read_response(&current_href, &response);
    }
    unreachable!("the redirect loop always returns at hop == MAX_REDIRECTS")
}

/// `readResponse`：内容类型 → 声明长度 → 读上限 → 解码 → 字符上限 → HTML→Markdown → 包装。
fn read_response(href: &str, response: &RawResponse) -> Result<WebFetchOutcome, String> {
    let content_type = header_value(&response.headers, "content-type").map(str::to_owned);
    let kind = web::classify_content_type(content_type.as_deref()).ok_or_else(|| {
        format!(
            "Unsupported content type \"{}\".",
            content_type.as_deref().unwrap_or("unknown")
        )
    })?;

    let declared = header_value(&response.headers, "content-length").map(js_number);
    if let Some(declared) = declared
        && declared.is_finite()
        && declared > MAX_RESPONSE_BYTES as f64
    {
        return Err(format!(
            "Response exceeds the maximum of {MAX_RESPONSE_BYTES} bytes."
        ));
    }

    let decoded = decode_body(
        &response.body,
        content_type.as_deref(),
        response.truncated_by_bytes,
    );
    let truncated_by_chars = utf16_len(&decoded) > MAX_BODY_CHARS;
    let body = if truncated_by_chars {
        slice_utf16(&decoded, MAX_BODY_CHARS)
    } else {
        decoded
    };
    let markdown = if kind == "html" {
        html_to_markdown(&body)
    } else {
        body
    };
    Ok(web::wrap_output(
        href,
        response.status,
        &markdown,
        response.truncated_by_bytes || truncated_by_chars,
    ))
}

/// `Number(value)` 的够用子集：空串 / 空白 → 0，非法 → NaN。
fn js_number(text: &str) -> f64 {
    let trimmed = trim_js(text);
    if trimmed.is_empty() {
        0.0
    } else {
        trimmed.parse::<f64>().unwrap_or(f64::NAN)
    }
}

/// `decodeBody(bytes, contentType, allowIncompleteUtf8)`（`web-fetch.ts:316-324`）。
///
/// TextDecoder 的 `fatal: false` 对 UTF-8 就是 `from_utf8_lossy`；`stream: true` 时未完成的
/// 尾序列被扣住（不会产出替换符），所以按字节截断时先剪掉残尾。
fn decode_body(bytes: &[u8], content_type: Option<&str>, allow_incomplete_utf8: bool) -> String {
    let label = web::charset_label(content_type);
    let label = label.trim().to_ascii_lowercase();
    let bytes = if allow_incomplete_utf8 {
        trim_incomplete_utf8_tail(bytes)
    } else {
        bytes
    };
    match label.as_str() {
        "iso-8859-1" | "iso8859-1" | "latin1" | "latin-1" | "l1" | "windows-1252" | "cp1252"
        | "x-cp1252" => decode_windows_1252(bytes),
        // utf-8 / ascii / 其余未知标签：Node 的 TextDecoder 标签未知时抛 RangeError，
        // 调用方 catch 之后回落到 utf-8；这里直接按 utf-8 容错解码。
        _ => String::from_utf8_lossy(bytes).into_owned(),
    }
}

/// `windows-1252`：0x80..=0x9F 是独立码位，其余与 Latin-1 相同。
fn decode_windows_1252(bytes: &[u8]) -> String {
    const HIGH: [char; 32] = [
        '\u{20AC}', '\u{0081}', '\u{201A}', '\u{0192}', '\u{201E}', '\u{2026}', '\u{2020}',
        '\u{2021}', '\u{02C6}', '\u{2030}', '\u{0160}', '\u{2039}', '\u{0152}', '\u{008D}',
        '\u{017D}', '\u{008F}', '\u{0090}', '\u{2018}', '\u{2019}', '\u{201C}', '\u{201D}',
        '\u{2022}', '\u{2013}', '\u{2014}', '\u{02DC}', '\u{2122}', '\u{0161}', '\u{203A}',
        '\u{0153}', '\u{009D}', '\u{017E}', '\u{0178}',
    ];
    bytes
        .iter()
        .map(|byte| match *byte {
            0x80..=0x9f => HIGH[(*byte - 0x80) as usize],
            other => other as char,
        })
        .collect()
}

/// `/[\uD800-\uDBFF][\uDC00-\uDFFF]/` 之外的残尾：按 UTF-8 前导字节算需要几个字节。
fn trim_incomplete_utf8_tail(bytes: &[u8]) -> &[u8] {
    let mut back = 1usize;
    while back <= 3.min(bytes.len()) {
        let byte = bytes[bytes.len() - back];
        if byte & 0xc0 == 0x80 {
            back += 1;
            continue;
        }
        if (0xc2..=0xf4).contains(&byte) {
            let need = if byte >= 0xf0 {
                4
            } else if byte >= 0xe0 {
                3
            } else {
                2
            };
            if back < need {
                return &bytes[..bytes.len() - back];
            }
        }
        break;
    }
    bytes
}

/// `Math.max(0, budget - elapsed)`；已经超时就抛抓取超时文案。
fn remaining_ms(tests: &TestOptions, started: Instant) -> Result<u64, String> {
    let budget = tests.fetch_timeout_ms.unwrap_or(WEB_FETCH_TIMEOUT_MS);
    let elapsed = started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
    if elapsed >= budget {
        return Err(web::web_fetch_timeout_message());
    }
    Ok(budget - elapsed)
}

fn fetch_send_error(error: SendError) -> String {
    match error {
        SendError::TimedOut => web::web_fetch_timeout_message(),
        SendError::Message(message) => message,
    }
}

// ---------------------------------------------------------------------------
// 请求拼装
// ---------------------------------------------------------------------------

/// `JSON.stringify(body)`：workspace 开了 `preserve_order`，键序与 Node 相同。
fn json_request(method: &str, url: &str, headers: Headers, body: &Value) -> HttpRequest {
    HttpRequest {
        method: method.to_owned(),
        url: url.to_owned(),
        headers,
        body: serde_json::to_vec(body).unwrap_or_default(),
    }
}

/// 测试用的端点改写：只换 origin，path/query 原样保留（端点路径仍能被断言）。
fn endpoint_url(url: &str, tests: &TestOptions) -> String {
    let Some(base) = tests.endpoint_base.as_deref() else {
        return url.to_owned();
    };
    let (path, query, _) = url_parts(url);
    let mut out = base.trim_end_matches('/').to_owned();
    out.push_str(&path);
    if let Some(query) = query {
        out.push('?');
        out.push_str(&query);
    }
    out
}

// ---------------------------------------------------------------------------
// URL：`new URL(...)` / `new URL(x, base)` 的够用子集
// ---------------------------------------------------------------------------

/// `new URL(raw).toString()` 的近似：scheme/主机规范化 + 路径点段消除 + 必要的百分号编码。
///
/// 偏差：不做 IDN（punycode）、不规范化 `%2e` 这类已编码点段、fragment 原样保留。
fn absolute_href(raw: &str) -> String {
    let trimmed = trim_js(raw);
    let Some(parsed) = web::parse_url(trimmed) else {
        return trimmed.to_owned();
    };
    if parsed.hostname.is_empty() {
        return trimmed.to_owned();
    }
    let (path, query, fragment) = url_parts(trimmed);
    let mut href = parsed.origin.clone();
    href.push_str(&encode_url_part(&remove_dot_segments(&path), false));
    if let Some(query) = query {
        href.push('?');
        href.push_str(&encode_url_part(&query, true));
    }
    if let Some(fragment) = fragment {
        href.push('#');
        href.push_str(&fragment);
    }
    href
}

/// `new URL(location, base)`：重定向的 `Location` 解析（相对路径 / 协议相对 / 查询 / 片段）。
fn resolve_url_reference(location: &str, base_href: &str, base: &ParsedUrl) -> Option<String> {
    let location = trim_js(location);
    if location.is_empty() {
        return Some(strip_fragment(base_href));
    }
    if has_url_scheme(location) {
        return Some(absolute_href(location));
    }
    if let Some(rest) = location.strip_prefix("//") {
        return Some(absolute_href(&format!("{}://{rest}", base.scheme)));
    }
    let (base_path, base_query, _) = url_parts(base_href);
    let origin = &base.origin;
    if location.starts_with('/') {
        return Some(absolute_href(&format!("{origin}{location}")));
    }
    if location.starts_with('?') {
        return Some(absolute_href(&format!("{origin}{base_path}{location}")));
    }
    if location.starts_with('#') {
        let mut href = format!("{origin}{base_path}");
        if let Some(query) = &base_query {
            href.push('?');
            href.push_str(query);
        }
        href.push_str(location);
        return Some(href);
    }
    let directory = match base_path.rfind('/') {
        Some(index) => &base_path[..=index],
        None => "/",
    };
    Some(absolute_href(&format!("{origin}{directory}{location}")))
}

fn strip_fragment(href: &str) -> String {
    href.split('#').next().unwrap_or(href).to_owned()
}

/// `^[a-zA-Z][a-zA-Z0-9+.-]*:`
fn has_url_scheme(text: &str) -> bool {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphabetic() => {}
        _ => return false,
    }
    for ch in chars {
        match ch {
            ':' => return true,
            c if c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.') => {}
            _ => return false,
        }
    }
    false
}

/// 拆出 `(path, query, fragment)`；path 至少是 `/`（WHATWG 对特殊 scheme 如此）。
fn url_parts(raw: &str) -> (String, Option<String>, Option<String>) {
    let text = trim_js(raw);
    let Some(colon) = text.find(':') else {
        return ("/".to_owned(), None, None);
    };
    let scheme = text[..colon].to_ascii_lowercase();
    let special = matches!(
        scheme.as_str(),
        "http" | "https" | "ws" | "wss" | "ftp" | "file"
    );
    let rest = &text[colon + 1..];
    let bytes = rest.as_bytes();
    let mut start = 0usize;
    if special {
        while start < bytes.len() && matches!(bytes[start], b'/' | b'\\') {
            start += 1;
        }
    } else if let Some(rest) = rest.strip_prefix("//") {
        let _ = rest;
        start = 2;
    } else {
        return ("/".to_owned(), None, None);
    }
    let after = &rest[start..];
    let authority_end = after
        .find(|c: char| matches!(c, '/' | '?' | '#') || (special && c == '\\'))
        .unwrap_or(after.len());
    let tail = &after[authority_end..];
    let (before_fragment, fragment) = match tail.split_once('#') {
        Some((before, fragment)) => (before, Some(fragment.to_owned())),
        None => (tail, None),
    };
    let (path, query) = match before_fragment.split_once('?') {
        Some((path, query)) => (path.to_owned(), Some(query.to_owned())),
        None => (before_fragment.to_owned(), None),
    };
    let path = if special {
        path.replace('\\', "/")
    } else {
        path
    };
    let path = if path.is_empty() {
        "/".to_owned()
    } else {
        path
    };
    (path, query, fragment)
}

/// RFC 3986 的点段消除（WHATWG 在 `..` 越过根时钳在根）。
fn remove_dot_segments(path: &str) -> String {
    let absolute = path.starts_with('/');
    let trailing = path.ends_with('/') || path.ends_with("/.") || path.ends_with("/..");
    let mut segments: Vec<&str> = Vec::new();
    for segment in path.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                segments.pop();
            }
            other => segments.push(other),
        }
    }
    let mut out = String::new();
    if absolute {
        out.push('/');
    }
    out.push_str(&segments.join("/"));
    if trailing && !out.ends_with('/') {
        out.push('/');
    }
    out
}

/// WHATWG 的百分号编码集里够用的那一部分：控制字符、空格、`" < > \` { }`、非 ASCII。
fn encode_url_part(text: &str, query: bool) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        let encode = match ch {
            c if (c as u32) <= 0x1f || c == '\u{7f}' => true,
            ' ' | '"' | '<' | '>' | '`' => true,
            '\'' => query,
            '{' | '}' => !query,
            c => (c as u32) > 0x7e,
        };
        if encode {
            let mut buffer = [0u8; 4];
            for byte in ch.encode_utf8(&mut buffer).as_bytes() {
                out.push('%');
                out.push(
                    char::from_digit(u32::from(byte >> 4), 16)
                        .unwrap()
                        .to_ascii_uppercase(),
                );
                out.push(
                    char::from_digit(u32::from(byte & 0x0f), 16)
                        .unwrap()
                        .to_ascii_uppercase(),
                );
            }
        } else {
            out.push(ch);
        }
    }
    out
}

// ---------------------------------------------------------------------------
// HTML → Markdown（turndown 的最小替代）
// ---------------------------------------------------------------------------

/// `turndown` + `@joplin/turndown-plugin-gfm` 的最小替代。
///
/// 规则（与 `web-fetch.ts:30-65` 的配置一致）：
///
/// - 标题 `#`~`######`（`headingStyle: "atx"`）；
/// - 段落 / div 等块级元素之间空一行；
/// - 无序列表 `- `、有序列表 `1. `（`bulletListMarker: "-"`）；
/// - 链接 `[text](href)`、图片 `![alt](src)`、加粗 `**`、斜体 `_`、行内代码 `` ` ``；
/// - `<pre>` 用围栏代码块（`codeBlockStyle: "fenced"`）；
/// - `<hr>` → `* * *`，`<br>` → 换行；
/// - 丢弃 `script/style/noscript/template/iframe/object/embed/head`、注释、`hidden`、
///   `aria-hidden="true"`、`input[type=hidden]`、`display:none` / `visibility:hidden|collapse`；
/// - 表格按 GFM 的 `| a | b |` + 分隔行（首行）。
///
/// 偏差（手写实现，刻意不做）：嵌套列表缩进、blockquote 逐行前缀、markdown 特殊字符转义、
/// 表格对齐、`language-*` 代码块语言、不带分号的 HTML 实体。
pub fn html_to_markdown(html: &str) -> String {
    let mut writer = MarkdownWriter::new();
    writer.scan(html);
    writer.finish()
}

#[derive(Debug)]
struct OpenElement {
    name: String,
    suppresses: bool,
}

#[derive(Debug)]
struct ListState {
    ordered: bool,
    next: u32,
}

#[derive(Debug, Default)]
struct TableState {
    rows: usize,
    cells: usize,
}

#[derive(Debug)]
struct MarkdownWriter {
    out: String,
    pending_space: bool,
    skip_depth: usize,
    open: Vec<OpenElement>,
    links: Vec<Option<String>>,
    lists: Vec<ListState>,
    table: Option<TableState>,
    pre_buffer: Option<String>,
    pres: Vec<String>,
}

impl MarkdownWriter {
    fn new() -> Self {
        Self {
            out: String::new(),
            pending_space: false,
            skip_depth: 0,
            open: Vec::new(),
            links: Vec::new(),
            lists: Vec::new(),
            table: None,
            pre_buffer: None,
            pres: Vec::new(),
        }
    }

    fn scan(&mut self, html: &str) {
        let mut cursor = 0usize;
        while cursor < html.len() {
            let Some(offset) = html[cursor..].find('<') else {
                self.text(&html[cursor..]);
                return;
            };
            let start = cursor + offset;
            if start > cursor {
                self.text(&html[cursor..start]);
            }
            if html[start..].starts_with("<!--") {
                cursor = html[start..]
                    .find("-->")
                    .map(|index| start + index + 3)
                    .unwrap_or(html.len());
                continue;
            }
            let Some(end) = find_tag_end(&html[start..]) else {
                return;
            };
            let raw = &html[start + 1..start + end];
            cursor = start + end + 1;
            if raw.starts_with('!') || raw.starts_with('?') {
                continue;
            }
            let closing = raw.starts_with('/');
            let body = raw.trim_start_matches('/').trim_end_matches('/').trim();
            let mut split = body.splitn(2, char::is_whitespace);
            let name = split.next().unwrap_or("").to_ascii_lowercase();
            if name.is_empty() {
                continue;
            }
            let attrs = split.next().unwrap_or("");
            let self_closing = raw.trim_end().ends_with('/');
            if closing {
                self.end_tag(&name);
            } else {
                self.start_tag(&name, attrs, self_closing);
            }
        }
    }

    fn start_tag(&mut self, name: &str, attrs: &str, self_closing: bool) {
        let suppress = is_removed_element(name) || attrs_hidden(name, attrs);
        if !self_closing && !is_void_element(name) {
            self.open.push(OpenElement {
                name: name.to_owned(),
                suppresses: suppress,
            });
        }
        if suppress {
            self.skip_depth += 1;
        }
        if self.skip_depth > 0 || (self.pre_buffer.is_some() && name != "pre") {
            return;
        }
        match name {
            "p" | "div" | "section" | "article" | "header" | "footer" | "main" | "nav"
            | "aside" | "figure" | "figcaption" | "form" | "fieldset" | "details" | "summary"
            | "dl" | "dt" | "dd" | "address" | "hgroup" | "center" => self.blank_before(),
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                self.blank_before();
                let level = name.as_bytes()[1] - b'0';
                for _ in 0..level {
                    self.out.push('#');
                }
                self.out.push(' ');
                self.pending_space = false;
            }
            "br" => self.break_line(),
            "hr" => {
                self.blank_before();
                self.out.push_str("* * *");
                self.blank_before();
            }
            "ul" | "ol" => {
                self.blank_before();
                self.lists.push(ListState {
                    ordered: name == "ol",
                    next: 1,
                });
            }
            "li" => {
                self.break_line();
                let marker = match self.lists.last_mut() {
                    Some(list) if list.ordered => {
                        let marker = format!("{}. ", list.next);
                        list.next += 1;
                        marker
                    }
                    _ => "- ".to_owned(),
                };
                self.out.push_str(&marker);
                self.pending_space = false;
            }
            "blockquote" => {
                self.blank_before();
                self.out.push_str("> ");
                self.pending_space = false;
            }
            "pre" => {
                self.blank_before();
                self.pre_buffer = Some(String::new());
            }
            "code" => self.open_marker("`"),
            "strong" | "b" => self.open_marker("**"),
            "em" | "i" => self.open_marker("_"),
            "a" => {
                let href = attribute(attrs, "href").filter(|href| !href.is_empty());
                match &href {
                    Some(href) => {
                        self.open_marker("[");
                        self.links.push(Some(href.clone()));
                    }
                    None => self.links.push(None),
                }
            }
            "img" => {
                if let Some(src) = attribute(attrs, "src").filter(|src| !src.is_empty()) {
                    let alt = attribute(attrs, "alt").unwrap_or_default();
                    let marker = format!("![{alt}]({src})");
                    self.open_marker(&marker);
                }
            }
            "table" => {
                self.blank_before();
                self.table = Some(TableState::default());
            }
            "tr" => {
                if let Some(table) = self.table.as_mut() {
                    table.cells = 0;
                }
                self.break_line();
                self.out.push('|');
                self.pending_space = false;
            }
            "th" | "td" => {
                if let Some(table) = self.table.as_mut() {
                    table.cells += 1;
                }
                if !self.out.ends_with('|') {
                    self.out.push('|');
                }
                self.out.push(' ');
                self.pending_space = false;
            }
            _ => {}
        }
    }

    fn end_tag(&mut self, name: &str) {
        let Some(index) = self.open.iter().rposition(|element| element.name == name) else {
            return;
        };
        while self.open.len() > index {
            if let Some(element) = self.open.pop()
                && element.suppresses
            {
                self.skip_depth = self.skip_depth.saturating_sub(1);
            }
        }
        if self.skip_depth > 0 || (self.pre_buffer.is_some() && name != "pre") {
            return;
        }
        match name {
            "p" | "div" | "section" | "article" | "header" | "footer" | "main" | "nav"
            | "aside" | "figure" | "figcaption" | "form" | "fieldset" | "details" | "summary"
            | "dl" | "dt" | "dd" | "address" | "hgroup" | "center" => self.blank_before(),
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "blockquote" | "table" => self.blank_before(),
            "li" => self.break_line(),
            "ul" | "ol" => {
                self.lists.pop();
                self.blank_before();
            }
            "pre" => {
                let buffer = self.pre_buffer.take().unwrap_or_default();
                self.push_code_block(&buffer);
            }
            "code" => self.close_marker("`"),
            "strong" | "b" => self.close_marker("**"),
            "em" | "i" => self.close_marker("_"),
            "a" => {
                if let Some(Some(href)) = self.links.pop() {
                    self.close_marker(&format!("]({href})"));
                }
            }
            "th" | "td" => {
                self.out.push_str(" |");
                self.pending_space = false;
            }
            "tr" => {
                self.break_line();
                if let Some(table) = self.table.as_mut() {
                    if table.rows == 0 && table.cells > 0 {
                        self.out.push('|');
                        for _ in 0..table.cells {
                            self.out.push_str(" --- |");
                        }
                    }
                    table.rows += 1;
                }
                self.break_line();
            }
            _ => {}
        }
    }

    fn text(&mut self, text: &str) {
        if self.skip_depth > 0 {
            return;
        }
        let decoded = decode_entities(text);
        if decoded.is_empty() {
            return;
        }
        if let Some(buffer) = self.pre_buffer.as_mut() {
            buffer.push_str(&decoded);
            return;
        }
        // 文本节点自己带的空白也算数：`</strong> and` 的 ` and ` 前面必须补一个空格，
        // 而 `pending_space` 在闭标记时已经被清掉了。
        let mut need_space =
            self.pending_space || decoded.chars().next().is_some_and(char::is_whitespace);
        for word in decoded.split_whitespace() {
            let space = need_space && !self.out.is_empty() && !self.out.ends_with('\n');
            if space {
                self.out.push(' ');
            }
            self.out.push_str(word);
            need_space = true;
        }
        self.pending_space = decoded.chars().last().is_some_and(char::is_whitespace);
    }

    fn open_marker(&mut self, marker: &str) {
        if !self.out.is_empty() && !self.out.ends_with('\n') && self.pending_space {
            self.out.push(' ');
        }
        self.out.push_str(marker);
        self.pending_space = false;
    }

    fn close_marker(&mut self, marker: &str) {
        self.out.push_str(marker);
        self.pending_space = false;
    }

    /// 确保前面是一个空行（块级元素之间）。`out` 为空时什么都不做。
    fn blank_before(&mut self) {
        if self.out.is_empty() {
            return;
        }
        while self.out.ends_with([' ', '\t']) {
            self.out.pop();
        }
        if !self.out.ends_with('\n') {
            self.out.push_str("\n\n");
        } else if !self.out.ends_with("\n\n") {
            self.out.push('\n');
        }
        self.pending_space = false;
    }

    /// 确保前面是一个换行（行内块之间）。
    fn break_line(&mut self) {
        if self.out.is_empty() {
            return;
        }
        while self.out.ends_with([' ', '\t']) {
            self.out.pop();
        }
        if !self.out.ends_with('\n') {
            self.out.push('\n');
        }
        self.pending_space = false;
    }

    /// `<pre>`：围栏代码块。内容先用占位符占位，收尾时才替换——后面压空行不能动代码块。
    fn push_code_block(&mut self, raw: &str) {
        let code = raw.trim_matches(['\n', '\r']).trim_end();
        let block = format!("```\n{code}\n```");
        let index = self.pres.len();
        self.pres.push(block);
        self.blank_before();
        self.out.push('\u{0}');
        self.out.push_str(&index.to_string());
        self.out.push('\u{0}');
        self.blank_before();
    }

    fn finish(self) -> String {
        let text = self.out;
        let mut joined = String::with_capacity(text.len());
        let mut blank_run = 0usize;
        for line in text.split('\n') {
            let line = line.trim_end_matches([' ', '\t']);
            if line.is_empty() {
                blank_run += 1;
                if blank_run > 1 {
                    continue;
                }
            } else {
                blank_run = 0;
            }
            if !joined.is_empty() {
                joined.push('\n');
            }
            joined.push_str(line);
        }
        let mut out = joined.trim().to_owned();
        for (index, code) in self.pres.iter().enumerate() {
            let placeholder = format!("\u{0}{index}\u{0}");
            out = out.replace(&placeholder, code);
        }
        out
    }
}

/// `<script ...>` 的结束位置：扫描到引号之外的 `>`。
fn find_tag_end(text: &str) -> Option<usize> {
    let mut quote: Option<char> = None;
    for (index, ch) in text.char_indices() {
        match (quote, ch) {
            (None, '"') | (None, '\'') => quote = Some(ch),
            (Some(open), other) if other == open => quote = None,
            (None, '>') => return Some(index),
            _ => {}
        }
    }
    None
}

fn is_removed_element(name: &str) -> bool {
    matches!(
        name,
        "script" | "style" | "noscript" | "template" | "iframe" | "object" | "embed" | "head"
    )
}

fn is_void_element(name: &str) -> bool {
    matches!(
        name,
        "area"
            | "base"
            | "br"
            | "col"
            | "embed"
            | "hr"
            | "img"
            | "input"
            | "link"
            | "meta"
            | "param"
            | "source"
            | "track"
            | "wbr"
    )
}

/// turndown 的 `removeNonVisibleContent` 过滤器（`web-fetch.ts:36-61`）。
fn attrs_hidden(tag: &str, attrs: &str) -> bool {
    for (name, value) in parse_attributes(attrs) {
        let lowered = value
            .as_deref()
            .map(|value| value.trim().to_ascii_lowercase());
        match name.as_str() {
            "hidden" => return true,
            "aria-hidden" if lowered.as_deref() == Some("true") => return true,
            "type" if tag == "input" && lowered.as_deref() == Some("hidden") => return true,
            "style" if value.as_deref().is_some_and(style_hides) => return true,
            _ => {}
        }
    }
    false
}

/// `display: none` / `visibility: hidden|collapse`（去掉 `!important` 再比）。
fn style_hides(style: &str) -> bool {
    for declaration in style.split(';') {
        let Some(separator) = declaration.find(':') else {
            continue;
        };
        let property = declaration[..separator].trim().to_ascii_lowercase();
        let raw = declaration[separator + 1..].trim().to_ascii_lowercase();
        let value = raw.trim_end_matches("!important").trim();
        if (property == "display" && value == "none")
            || (property == "visibility" && (value == "hidden" || value == "collapse"))
        {
            return true;
        }
    }
    false
}

/// `name="value"` / `name='value'` / 裸 `name`；名字小写，值原样。
fn parse_attributes(attrs: &str) -> Vec<(String, Option<String>)> {
    let mut out = Vec::new();
    let mut rest = attrs;
    while !rest.is_empty() {
        rest = rest.trim_start();
        if rest.is_empty() {
            break;
        }
        let name_end = rest
            .find(|c: char| c.is_whitespace() || c == '=')
            .unwrap_or(rest.len());
        let name = rest[..name_end].to_ascii_lowercase();
        rest = &rest[name_end..];
        if rest.starts_with('=') {
            rest = rest[1..].trim_start();
            let (value, after) = match rest.chars().next() {
                Some(quote @ ('"' | '\'')) => {
                    let inner = &rest[quote.len_utf8()..];
                    match inner.find(quote) {
                        Some(end) => (inner[..end].to_owned(), &inner[end + quote.len_utf8()..]),
                        None => (inner.to_owned(), ""),
                    }
                }
                _ => {
                    let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
                    (rest[..end].to_owned(), &rest[end..])
                }
            };
            out.push((name, Some(decode_entities(&value))));
            rest = after;
        } else {
            out.push((name, None));
        }
    }
    out
}

fn attribute(attrs: &str, name: &str) -> Option<String> {
    parse_attributes(attrs)
        .into_iter()
        .find(|(key, _)| key == name)
        .and_then(|(_, value)| value)
}

/// 常见命名实体 + 十进制 / 十六进制数字实体；其余原样保留。
fn decode_entities(text: &str) -> String {
    if !text.contains('&') {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(index) = rest.find('&') {
        out.push_str(&rest[..index]);
        rest = &rest[index..];
        let entity = rest
            .find(';')
            .filter(|semi| *semi > 1 && *semi <= 12)
            .map(|semi| (&rest[1..semi], semi));
        let Some((name, semi)) = entity else {
            out.push('&');
            rest = &rest[1..];
            continue;
        };
        match decode_entity(name) {
            Some(ch) => {
                out.push(ch);
                rest = &rest[semi + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

fn decode_entity(name: &str) -> Option<char> {
    let named = match name {
        "amp" | "AMP" => Some('&'),
        "lt" | "LT" => Some('<'),
        "gt" | "GT" => Some('>'),
        "quot" | "QUOT" => Some('"'),
        "apos" => Some('\''),
        "nbsp" => Some(' '),
        "ndash" => Some('–'),
        "mdash" => Some('—'),
        "hellip" => Some('…'),
        "lsquo" => Some('‘'),
        "rsquo" => Some('’'),
        "ldquo" => Some('“'),
        "rdquo" => Some('”'),
        "copy" => Some('©'),
        "reg" => Some('®'),
        "trade" => Some('™'),
        "middot" => Some('·'),
        "bull" => Some('•'),
        "laquo" => Some('«'),
        "raquo" => Some('»'),
        "deg" => Some('°'),
        "times" => Some('×'),
        _ => None,
    };
    if named.is_some() {
        return named;
    }
    let body = name.strip_prefix('#')?;
    let code = match body.strip_prefix('x').or_else(|| body.strip_prefix('X')) {
        Some(hex) => u32::from_str_radix(hex, 16).ok()?,
        None => body.parse::<u32>().ok()?,
    };
    char::from_u32(code)
}

// ---------------------------------------------------------------------------
// 网络层：专用线程 + 命令通道
// ---------------------------------------------------------------------------

/// 一次出站请求的原始回执。
#[derive(Debug)]
struct RawResponse {
    status: u16,
    headers: Headers,
    body: Vec<u8>,
    truncated_by_bytes: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum SendError {
    /// 抓取的总预算用完（Node 的 `WEB_FETCH_TIMEOUT_MS` abort）。
    TimedOut,
    Message(String),
}

/// 超时口径：`Headers` = 只卡响应头（`fetchWithRetry` 的 `timeoutMs`），
/// `Whole` = 整个请求 + 读体（`fetchWebPage` 的总预算）。
#[derive(Debug, Clone, Copy)]
enum Deadline {
    Headers(u64),
    Whole(u64),
}

impl Deadline {
    fn budget_ms(self) -> u64 {
        match self {
            Self::Headers(ms) | Self::Whole(ms) => ms,
        }
    }
}

enum Command {
    Send {
        request: HttpRequest,
        proxy: Option<String>,
        follow_redirects: bool,
        deadline: Deadline,
        reply: std_mpsc::Sender<Result<RawResponse, SendError>>,
    },
    Shutdown,
}

/// 进程级的 HTTP worker：一条线程 + 一个 current-thread runtime + client 缓存。
struct WebHost {
    commands: tokio::sync::mpsc::UnboundedSender<Command>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl WebHost {
    fn start() -> Result<Self, String> {
        let (commands, mut receiver) = tokio::sync::mpsc::unbounded_channel::<Command>();
        let thread = std::thread::Builder::new()
            .name("meow-web".to_owned())
            .spawn(move || {
                let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                else {
                    return;
                };
                runtime.block_on(async move {
                    let mut state = WorkerState::default();
                    while let Some(command) = receiver.recv().await {
                        match command {
                            Command::Send {
                                request,
                                proxy,
                                follow_redirects,
                                deadline,
                                reply,
                            } => {
                                let result = send_http(
                                    &mut state,
                                    request,
                                    proxy,
                                    follow_redirects,
                                    deadline,
                                )
                                .await;
                                let _ = reply.send(result);
                            }
                            Command::Shutdown => break,
                        }
                    }
                });
            })
            .map_err(|error| error.to_string())?;
        Ok(Self {
            commands,
            thread: Mutex::new(Some(thread)),
        })
    }

    fn send(
        &self,
        request: HttpRequest,
        follow_redirects: bool,
        deadline: Deadline,
    ) -> Result<RawResponse, SendError> {
        let (reply, receiver) = std_mpsc::channel();
        let proxy = current_proxy_for(&request.url);
        self.commands
            .send(Command::Send {
                request,
                proxy,
                follow_redirects,
                deadline,
                reply,
            })
            .map_err(|_| SendError::Message("Web transport is gone.".to_owned()))?;
        match receiver.recv() {
            Ok(result) => result,
            Err(_) => Err(SendError::Message(
                "Web transport stopped before answering.".to_owned(),
            )),
        }
    }
}

impl Drop for WebHost {
    fn drop(&mut self) {
        let _ = self.commands.send(Command::Shutdown);
        let handle = self
            .thread
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(handle) = handle {
            let _ = handle.join();
        }
    }
}

/// client 按 `(代理, 是否跟随重定向)` 缓存：Node 也按代理地址缓存 dispatcher。
#[derive(Default)]
struct WorkerState {
    clients: Vec<CachedClient>,
}

struct CachedClient {
    proxy: Option<String>,
    follow_redirects: bool,
    client: Client,
}

impl WorkerState {
    fn client(&mut self, proxy: Option<&str>, follow_redirects: bool) -> Result<Client, String> {
        if let Some(entry) = self.clients.iter().find(|entry| {
            entry.proxy.as_deref() == proxy && entry.follow_redirects == follow_redirects
        }) {
            return Ok(entry.client.clone());
        }
        let transport = if follow_redirects {
            ReqwestTransport::new(proxy)
        } else {
            // 网页抓取自己逐跳处理重定向（同源 / 私网 / 5 跳），不能让 reqwest 内部跟完。
            ReqwestTransport::without_redirects(proxy)
        }
        .map_err(|error| error.to_string())?;
        let client = Client::new(Arc::new(transport));
        self.clients.push(CachedClient {
            proxy: proxy.map(str::to_owned),
            follow_redirects,
            client: client.clone(),
        });
        Ok(client)
    }
}

async fn send_http(
    state: &mut WorkerState,
    request: HttpRequest,
    proxy: Option<String>,
    follow_redirects: bool,
    deadline: Deadline,
) -> Result<RawResponse, SendError> {
    let client = state
        .client(proxy.as_deref(), follow_redirects)
        .map_err(SendError::Message)?;
    let retry = RetryOptions {
        timeout_ms: deadline.budget_ms(),
        ..Default::default()
    };
    let attempt = async {
        let response = client
            .fetch_with_retry(&request, &retry, None)
            .await
            .map_err(|error| match (&deadline, error) {
                // 总预算内没等到响应头：与 Node 的 10s abort 同一个结论。
                (Deadline::Whole(_), NetError::ResponseTimeout { .. }) => SendError::TimedOut,
                (_, error) => SendError::Message(error.to_string()),
            })?;
        let status = response.status;
        let headers = response.headers;
        let (body, truncated_by_bytes) = read_body(response.body).await?;
        Ok(RawResponse {
            status,
            headers,
            body,
            truncated_by_bytes,
        })
    };
    match deadline {
        Deadline::Headers(_) => attempt.await,
        Deadline::Whole(budget) => {
            match tokio::time::timeout(Duration::from_millis(budget), attempt).await {
                Ok(result) => result,
                Err(_) => Err(SendError::TimedOut),
            }
        }
    }
}

/// `readCapped`：最多读 `MAX_RESPONSE_BYTES`，超出部分截掉并标记。
async fn read_body(mut body: ByteStream) -> Result<(Vec<u8>, bool), SendError> {
    let mut chunks: Vec<Vec<u8>> = Vec::new();
    let mut total = 0usize;
    let mut truncated = false;
    while let Some(item) = body.next().await {
        let chunk = item.map_err(|error| SendError::Message(error.to_string()))?;
        let remaining = MAX_RESPONSE_BYTES.saturating_sub(total);
        if chunk.len() > remaining {
            chunks.push(chunk[..remaining].to_vec());
            total += remaining;
            truncated = true;
            break;
        }
        total += chunk.len();
        chunks.push(chunk);
    }
    let mut bytes = Vec::with_capacity(total);
    for chunk in chunks {
        bytes.extend_from_slice(&chunk);
    }
    Ok((bytes, truncated))
}

static GLOBAL: OnceLock<Option<WebHost>> = OnceLock::new();

fn global_host() -> Option<&'static WebHost> {
    GLOBAL.get_or_init(|| WebHost::start().ok()).as_ref()
}

/// `resolveProxyUrl(config, { target })`：每次都读当前运态，`NO_PROXY` 按目标主机放行。
///
/// Node 的 `PUT /config/proxy` 调 `setProxyConfig` 后下一次出站请求就用新值；
/// 这里没有缓存代理地址，`client` 缓存按解析后的地址分键，所以热切换同样立刻生效。
fn current_proxy_for(target: &str) -> Option<String> {
    crate::settings_bridge::proxy_url(&RuntimeSettings::shared(), Some(target), &|name| {
        std::env::var(name).ok()
    })
}

// ---------------------------------------------------------------------------
// 单测（纯函数：URL / HTML / 解码）
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn absolute_href_normalizes_like_whatwg() {
        assert_eq!(absolute_href("https://example.com"), "https://example.com/");
        assert_eq!(
            absolute_href("https://example.com/a/b?q=1#frag"),
            "https://example.com/a/b?q=1#frag"
        );
        assert_eq!(
            absolute_href("https://Example.COM/a/../b"),
            "https://example.com/b"
        );
        assert_eq!(
            absolute_href("https://example.com/a b"),
            "https://example.com/a%20b"
        );
        assert_eq!(
            absolute_href("https://example.com/中文"),
            "https://example.com/%E4%B8%AD%E6%96%87"
        );
        assert_eq!(
            absolute_href("https://example.com:8443/"),
            "https://example.com:8443/"
        );
    }

    #[test]
    fn redirect_locations_resolve_against_the_current_url() {
        let base = web::parse_url("https://example.com/a/b?x=1").unwrap();
        let base_href = absolute_href("https://example.com/a/b?x=1");
        assert_eq!(
            resolve_url_reference("/next", &base_href, &base).as_deref(),
            Some("https://example.com/next")
        );
        assert_eq!(
            resolve_url_reference("c", &base_href, &base).as_deref(),
            Some("https://example.com/a/c")
        );
        assert_eq!(
            resolve_url_reference("?y=2", &base_href, &base).as_deref(),
            Some("https://example.com/a/b?y=2")
        );
        assert_eq!(
            resolve_url_reference("//other.example/x", &base_href, &base).as_deref(),
            Some("https://other.example/x")
        );
        assert_eq!(
            resolve_url_reference("https://evil.example/x", &base_href, &base).as_deref(),
            Some("https://evil.example/x")
        );
        assert_eq!(
            resolve_url_reference("", &base_href, &base).as_deref(),
            Some("https://example.com/a/b?x=1")
        );
    }

    #[test]
    fn html_headings_paragraphs_and_scripts() {
        let markdown = html_to_markdown(
            "<html><head><title>T</title><style>.x{display:none}</style></head><body><h1>Hello</h1><p>World</p><script>alert(1)</script></body></html>",
        );
        assert_eq!(markdown, "# Hello\n\nWorld");
        assert!(!markdown.contains("alert(1)"));
        assert!(!markdown.contains("display:none"));
        assert!(!markdown.contains('T'));
    }

    #[test]
    fn html_inline_markup_and_lists() {
        let markdown = html_to_markdown(
            "<p>a <strong>bold</strong> and <a href=\"https://example.com/x\">link</a></p><ul><li>one</li><li>two</li></ul><ol><li>first</li></ol>",
        );
        assert_eq!(
            markdown,
            "a **bold** and [link](https://example.com/x)\n\n- one\n- two\n\n1. first"
        );
    }

    #[test]
    fn html_code_and_hidden_content() {
        let markdown = html_to_markdown(
            "<pre><code>let x = 1;\nlet y = 2;</code></pre><div hidden>secret</div><p style=\"display: none !important\">gone</p>",
        );
        assert!(markdown.contains("```\nlet x = 1;\nlet y = 2;\n```"));
        assert!(!markdown.contains("secret"));
        assert!(!markdown.contains("gone"));
    }

    #[test]
    fn html_entities_are_decoded() {
        assert_eq!(
            html_to_markdown("<p>a &amp; b &lt;c&gt; &#65;</p>"),
            "a & b <c> A"
        );
    }

    #[test]
    fn charset_labels_decode_utf8_and_latin1() {
        assert_eq!(
            decode_body("héllo".as_bytes(), Some("text/plain; charset=utf-8"), false),
            "héllo"
        );
        assert_eq!(
            decode_body(
                &[0x63, 0x61, 0x66, 0xe9],
                Some("text/html; charset=iso-8859-1"),
                false
            ),
            "café"
        );
        // 未标 charset 默认 utf-8
        assert_eq!(decode_body(b"plain", None, false), "plain");
    }

    #[test]
    fn deepseek_results_map_to_sources() {
        let payload = json!({
            "results": [
                { "url": " https://example.com/a ", "title": "A", "snippet": "s", "summary": "m", "date": "2026-01-01" },
                { "url": "" },
                "not-an-object",
                { "url": "https://example.com/a", "title": "dup" }
            ]
        });
        let sources = parse_deepseek_search(&payload, 8);
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].url, "https://example.com/a");
        assert_eq!(sources[0].title.as_deref(), Some("A"));
        assert_eq!(sources[0].snippet.as_deref(), Some("s"));
        assert_eq!(sources[0].summary.as_deref(), Some("m"));
        assert_eq!(sources[0].published_at.as_deref(), Some("2026-01-01"));
        assert!(parse_deepseek_search(&json!({}), 8).is_empty());
    }

    #[test]
    fn endpoint_override_keeps_the_path() {
        let tests = TestOptions {
            endpoint_base: Some("http://127.0.0.1:9/".to_owned()),
            ..TestOptions::default()
        };
        assert_eq!(
            endpoint_url("https://api.deepseek.com/v1/tools/search", &tests),
            "http://127.0.0.1:9/v1/tools/search"
        );
        assert_eq!(
            endpoint_url(
                "https://api.anthropic.com/v1/messages",
                &TestOptions::default()
            ),
            "https://api.anthropic.com/v1/messages"
        );
    }
}
