//! 进程内运行态开关（Node `src/server/server.ts` 模块级 `let` 的迁移）。
//!
//! 出处（全部在 `src/server/server.ts`，默认值与初值来源逐条对齐）：
//!
//! | 状态 | Node 变量 | 初始化 | 行号 |
//! | --- | --- | --- | --- |
//! | 记忆总开关 | `memoryEnabled` | `readMemoryFromEnv()` | `:732`、`:408-415` |
//! | 自我学习 | `learningEnabled` | `readLearningFromEnv()` | `:734`、`:417-423` |
//! | 供应商故障转移 | `providerFallbackEnabled` | `readProviderFallbackFromEnv()` | `:736`、`:425-431` |
//! | 辅助任务模型 | `auxProviderId` | `readAuxProviderIdFromEnv()` | `:730`、`:433-436` |
//! | 并行子 Agent 上限 | `runtime.subagentLimitOverrides` | `readSubagentLimitsFromEnv()` | `runtime.ts:1301`、`agent-profiles.ts:207-223` |
//! | 网页搜索/获取 | `runtime.webConfig` | `readWebConfigFromEnv()` | `runtime.ts:1299`、`web-search.ts:61-104` |
//! | 机器人贡献者 | `git-identity.ts` 的 `enabled` | `MEOWCODE_BOT_CONTRIBUTOR === "1"` + hooks 目录 | `git-identity.ts:9-20` |
//! | 网络代理 | `proxyConfig` | `readProxyFromEnv()` + `getProxyConfig()` | `:740`、`proxy.ts:33,91-100` |
//! | 指令导入 | `instructionSettings` | `MEOWCODE_INCLUDE_AGENTS_MD !== "0"` 等 | `:742-745` |
//! | 语色 | `speechStyle` | `readSpeechStyleFromEnv()` | `:747`、`speech-style.ts:53-56` |
//! | 命令沙箱 | 进程级单例 | `readSandboxSettingsFromEnv()` | `:749`、`sandbox/policy.ts:57-79` |
//!
//! Node 的语义是「进程内单例 + 启动时 env 给初值 + PUT 热切换后广播到所有 runtime」。
//! Rust 侧对应：一个 [`RuntimeSettings`] 实例由 app 持有一份（[`RuntimeSettings::shared`]），
//! 所有读取方拿到的都是同一份；测试可以自己构造实例，避免进程级 env 与并行用例互相污染。
//!
//! 这里刻意不做「更宽容」的归一化：`=== true`、`=== "0"`、`Math.floor`、`trim` 的比较
//! 语义全部照抄 Node，因为它们决定 PUT 的响应字节。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};

use meow_sandbox::jsstr::js_trim;
use meow_sandbox::{SandboxSettings, default_sandbox_settings, normalize_sandbox_settings};
use serde_json::Value;

/// `AGENT_PROFILE_IDS`（`agent-profiles.ts:176`）：顺序就是 `normalizeSubagentLimits`
/// 输出对象的键序，也是 `/config/agent-limits` 响应里 `limits` 的键序。
pub const AGENT_PROFILE_IDS: [&str; 3] = ["standard", "minimal", "complex"];

/// `SubagentLimits = Partial<Record<AgentProfileId, number>>`：只保留出现过的档位，
/// 顺序固定为 [`AGENT_PROFILE_IDS`]，值已被归一化到 `1..=10`。
pub type SubagentLimits = Vec<(&'static str, u8)>;

/// `normalizeSubagentLimits(value)`（`agent-profiles.ts:207`）：
/// 非对象（含数组、null）→ 空；只认三个档位；有限数字取 `floor` 后夹到 `1..=10`。
pub fn normalize_subagent_limits(value: Option<&Value>) -> SubagentLimits {
    let Some(Value::Object(map)) = value else {
        return Vec::new();
    };
    let mut limits = Vec::new();
    for id in AGENT_PROFILE_IDS {
        let Some(Value::Number(number)) = map.get(id) else {
            continue;
        };
        let Some(raw) = number.as_f64() else {
            continue;
        };
        if !raw.is_finite() {
            continue;
        }
        // `Math.max(1, Math.min(10, Math.floor(raw)))`；JSON 里不会有 NaN/Infinity，
        // 但仍然照抄有限性判断，防止 serde_json 之外的调用方绕过。
        let clamped = raw.floor().clamp(1.0, 10.0) as u8;
        limits.push((id, clamped));
    }
    limits
}

/// `WebSearchProviderKind`（`web-search.ts:36`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebSearchProviderKind {
    Auto,
    ProviderNative,
    DeepseekSearchApi,
    Off,
}

impl WebSearchProviderKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::ProviderNative => "provider-native",
            Self::DeepseekSearchApi => "deepseek-search-api",
            Self::Off => "off",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "auto" => Some(Self::Auto),
            "provider-native" => Some(Self::ProviderNative),
            "deepseek-search-api" => Some(Self::DeepseekSearchApi),
            "off" => Some(Self::Off),
            _ => None,
        }
    }
}

/// `WebFetchProviderKind`（`web-search.ts:37`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebFetchProviderKind {
    Auto,
    Http,
    DeepseekFetchApi,
}

impl WebFetchProviderKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Http => "http",
            Self::DeepseekFetchApi => "deepseek-fetch-api",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "auto" => Some(Self::Auto),
            "http" => Some(Self::Http),
            "deepseek-fetch-api" => Some(Self::DeepseekFetchApi),
            _ => None,
        }
    }
}

/// `WebConfig`（`web-search.ts:41-47`）。`deepseek_api_key` 只在内存里，不回显。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebConfig {
    pub search_provider: WebSearchProviderKind,
    pub fetch_provider: WebFetchProviderKind,
    pub send_original_question: bool,
    pub deepseek_api_key: String,
}

impl Default for WebConfig {
    fn default() -> Self {
        // `readWebConfigFromEnv` 的基线（`web-search.ts:95-103`）
        Self {
            search_provider: WebSearchProviderKind::Auto,
            fetch_provider: WebFetchProviderKind::Auto,
            send_original_question: true,
            deepseek_api_key: String::new(),
        }
    }
}

/// `normalizeWebConfig(current, patch)`（`web-search.ts:61`）：
/// 非法枚举保留 current；布尔才覆盖；key 是字符串就 trim（**空串也会覆盖**）。
pub fn normalize_web_config(current: &WebConfig, patch: Option<&Value>) -> WebConfig {
    let get = |key: &str| patch.and_then(|body| body.get(key).cloned());
    let search = get("searchProvider")
        .and_then(|value| value.as_str().map(str::to_owned))
        .and_then(|value| WebSearchProviderKind::parse(&value))
        .unwrap_or(current.search_provider);
    let fetch = get("fetchProvider")
        .and_then(|value| value.as_str().map(str::to_owned))
        .and_then(|value| WebFetchProviderKind::parse(&value))
        .unwrap_or(current.fetch_provider);
    let send_original_question = match get("sendOriginalQuestion") {
        Some(Value::Bool(value)) => value,
        _ => current.send_original_question,
    };
    let deepseek_api_key = match get("deepseekApiKey") {
        Some(Value::String(value)) => js_trim(&value).to_owned(),
        _ => current.deepseek_api_key.clone(),
    };
    WebConfig {
        search_provider: search,
        fetch_provider: fetch,
        send_original_question,
        deepseek_api_key,
    }
}

/// `SpeechStyle`（`speech-style.ts:2`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpeechStyle {
    Normal,
    Tafei,
    Dazui,
}

impl SpeechStyle {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Tafei => "tafei",
            Self::Dazui => "dazui",
        }
    }

    /// `isSpeechStyle`：PUT 的校验用它，非法值要回 400 而不是回落。
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "normal" => Some(Self::Normal),
            "tafei" => Some(Self::Tafei),
            "dazui" => Some(Self::Dazui),
            _ => None,
        }
    }

    /// `readSpeechStyleFromEnv`：`trim().toLowerCase()` 后未知值回落 normal。
    pub fn parse_lenient(value: &str) -> Self {
        Self::parse(&js_trim(value).to_lowercase()).unwrap_or(Self::Normal)
    }
}

/// `ProxyMode`（`proxy.ts:12`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProxyMode {
    Direct,
    System,
    Manual,
}

impl ProxyMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Direct => "direct",
            Self::System => "system",
            Self::Manual => "manual",
        }
    }

    /// `isProxyMode`：PUT 的校验用它。
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "direct" => Some(Self::Direct),
            "system" => Some(Self::System),
            "manual" => Some(Self::Manual),
            _ => None,
        }
    }
}

/// `ProxyConfig`（`proxy.ts:24-26`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProxyConfig {
    pub mode: ProxyMode,
    pub url: String,
}

impl Default for ProxyConfig {
    fn default() -> Self {
        // `DEFAULT_PROXY_CONFIG`（`proxy.ts:24`）
        Self {
            mode: ProxyMode::Direct,
            url: String::new(),
        }
    }
}

/// `InstructionSettings`（`instructions.ts:48`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InstructionSettings {
    pub include_agents_md: bool,
    pub include_claude_md: bool,
}

impl Default for InstructionSettings {
    fn default() -> Self {
        // server.ts:742-745：两者都是 `!== "0"`，缺省为 true。
        Self {
            include_agents_md: true,
            include_claude_md: true,
        }
    }
}

/// `process.platform` 的 Node 字符串。
pub fn node_platform() -> &'static str {
    if cfg!(target_os = "windows") {
        "win32"
    } else if cfg!(target_os = "macos") || cfg!(target_os = "ios") {
        "darwin"
    } else if cfg!(target_os = "linux") {
        "linux"
    } else if cfg!(target_os = "freebsd") {
        "freebsd"
    } else if cfg!(target_os = "openbsd") {
        "openbsd"
    } else if cfg!(target_os = "netbsd") {
        "netbsd"
    } else if cfg!(target_os = "android") {
        "android"
    } else {
        "unknown"
    }
}

/// 进程内运行态。每个字段的读写语义与 Node 的模块级 `let` 一一对应。
static SHARED: RwLock<Option<Arc<RuntimeSettings>>> = RwLock::new(None);

pub struct RuntimeSettings {
    memory_enabled: AtomicBool,
    learning_enabled: AtomicBool,
    provider_fallback_enabled: AtomicBool,
    aux_provider_id: RwLock<Option<String>>,
    island_provider_id: RwLock<Option<String>>,
    subagent_limits: RwLock<SubagentLimits>,
    web_config: RwLock<WebConfig>,
    bot_contributor_enabled: AtomicBool,
    /// `git-identity.ts:9` 的 `HOOKS_DIR`：构造时读一次，运行中不变。
    git_hooks_dir: Option<String>,
    proxy: RwLock<ProxyConfig>,
    instructions: RwLock<InstructionSettings>,
    speech_style: RwLock<SpeechStyle>,
    sandbox: RwLock<SandboxSettings>,
}

fn read_boolish(value: Option<String>, default: bool) -> bool {
    let Some(raw) = value else {
        return default;
    };
    if js_trim(&raw).is_empty() {
        return default;
    }
    let normalized = js_trim(&raw).to_lowercase();
    normalized == "1" || normalized == "true" || normalized == "on"
}

fn read_memory(value: Option<String>) -> bool {
    // `server.ts:408-415`：`??` 只在 null/undefined 时取后者；未设置或空串 = 开；
    // 只有 `0` / `false`（不区分大小写）关。
    let Some(raw) = value else {
        return true;
    };
    if js_trim(&raw).is_empty() {
        return true;
    }
    let normalized = js_trim(&raw).to_lowercase();
    normalized != "0" && normalized != "false"
}

impl RuntimeSettings {
    /// 全默认值（不读 env）：测试与「Node 无 env 启动」的基线。
    pub fn defaults() -> Self {
        Self::from_lookup(|_| None)
    }

    /// 读进程环境，等价于 Node `startServer` 里的逐项初始化。
    pub fn from_env() -> Self {
        Self::from_lookup(|key| std::env::var(key).ok())
    }

    /// 用任意 env 读取器构造：单测可以注入固定 map，避免并行用例互相污染。
    pub fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Self {
        let memory_enabled =
            read_memory(lookup("MEOWCODE_MEMORY").or_else(|| lookup("MEOWCODE_MEMORY_EXTRACTION")));
        let learning_enabled = read_boolish(lookup("MEOWCODE_SELF_LEARNING"), false);
        let provider_fallback_enabled = read_boolish(lookup("MEOWCODE_PROVIDER_FALLBACK"), false);

        let aux_provider_id = lookup("MEOWCODE_AUX_PROVIDER_ID")
            .map(|raw| js_trim(&raw).to_owned())
            .filter(|raw| !raw.is_empty());
        let island_provider_id = lookup("MEOWCODE_ISLAND_PROVIDER_ID")
            .map(|raw| js_trim(&raw).to_owned())
            .filter(|raw| !raw.is_empty());

        let subagent_limits = lookup("MEOWCODE_AGENT_LIMITS")
            .map(|raw| match serde_json::from_str::<Value>(&raw) {
                Ok(parsed) => normalize_subagent_limits(Some(&parsed)),
                // `agent-profiles.ts:219-223`：解析失败按未设置处理。
                Err(_) => Vec::new(),
            })
            .unwrap_or_default();

        let web_config = read_web_config(&lookup);

        let git_hooks_dir = lookup("MEOWCODE_GIT_HOOKS_DIR")
            .map(|raw| js_trim(&raw).to_owned())
            .filter(|raw| !raw.is_empty());
        let bot_contributor_enabled =
            lookup("MEOWCODE_BOT_CONTRIBUTOR").as_deref() == Some("1") && git_hooks_dir.is_some();

        let proxy = read_proxy_config(&lookup);
        let instructions = InstructionSettings {
            include_agents_md: lookup("MEOWCODE_INCLUDE_AGENTS_MD").as_deref() != Some("0"),
            include_claude_md: lookup("MEOWCODE_INCLUDE_CLAUDE_MD").as_deref() != Some("0"),
        };
        let speech_style = lookup("MEOWCODE_SPEECH_STYLE")
            .map(|raw| SpeechStyle::parse_lenient(&raw))
            .unwrap_or(SpeechStyle::Normal);
        let sandbox = read_sandbox_settings(&lookup);

        Self {
            memory_enabled: AtomicBool::new(memory_enabled),
            learning_enabled: AtomicBool::new(learning_enabled),
            provider_fallback_enabled: AtomicBool::new(provider_fallback_enabled),
            aux_provider_id: RwLock::new(aux_provider_id),
            island_provider_id: RwLock::new(island_provider_id),
            subagent_limits: RwLock::new(subagent_limits),
            web_config: RwLock::new(web_config),
            bot_contributor_enabled: AtomicBool::new(bot_contributor_enabled),
            git_hooks_dir,
            proxy: RwLock::new(proxy),
            instructions: RwLock::new(instructions),
            speech_style: RwLock::new(speech_style),
            sandbox: RwLock::new(sandbox),
        }
    }

    /// 进程级单例：Node 的模块级 `let` 在 Rust 的等价物。首次调用时读 env。
    pub fn shared() -> Arc<Self> {
        if let Some(settings) = SHARED.read().ok().and_then(|slot| slot.clone()) {
            return settings;
        }
        let mut slot = SHARED.write().expect("RuntimeSettings 单例锁");
        slot.get_or_insert_with(Self::fresh_from_env).clone()
    }

    /// 重新按当前 env 造一份单例（契约 / 集成测试用：cases.json 逐用例切 env，
    /// Node 那边每个用例是一个新进程，这里用同一条路重读）。生产不调用。
    pub fn reseed_from_env() -> Arc<Self> {
        let settings = Self::fresh_from_env();
        if let Ok(mut slot) = SHARED.write() {
            *slot = Some(settings.clone());
        }
        settings
    }

    fn fresh_from_env() -> Arc<Self> {
        let settings = Arc::new(Self::from_env());
        // exec 层（meow-sandbox 单例）也要看到 env 里的沙箱初值，否则首条命令
        // 会用默认（关闭）策略，与 Node `setSandboxSettings(readSandboxSettingsFromEnv())`
        // 的启动顺序不一致。
        settings.mirror_sandbox_to_exec();
        settings
    }

    pub fn memory_enabled(&self) -> bool {
        self.memory_enabled.load(Ordering::SeqCst)
    }

    pub fn set_memory_enabled(&self, value: bool) {
        self.memory_enabled.store(value, Ordering::SeqCst);
    }

    pub fn learning_enabled(&self) -> bool {
        self.learning_enabled.load(Ordering::SeqCst)
    }

    pub fn set_learning_enabled(&self, value: bool) {
        self.learning_enabled.store(value, Ordering::SeqCst);
    }

    pub fn provider_fallback_enabled(&self) -> bool {
        self.provider_fallback_enabled.load(Ordering::SeqCst)
    }

    pub fn set_provider_fallback_enabled(&self, value: bool) {
        self.provider_fallback_enabled
            .store(value, Ordering::SeqCst);
    }

    /// 辅助任务专用模型：`None` = 跟随主模型（Node 的 `null`）。
    pub fn aux_provider(&self) -> Option<String> {
        self.aux_provider_id
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub fn aux_provider_id(&self) -> Option<String> {
        self.aux_provider()
    }

    pub fn set_aux_provider(&self, value: Option<String>) {
        let normalized = value
            .map(|raw| js_trim(&raw).to_owned())
            .filter(|raw| !raw.is_empty());
        *self
            .aux_provider_id
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = normalized;
    }

    /// 悬浮岛模型：`None` = 跟随会话当前模型（Node 的 `null`）。
    pub fn island_provider(&self) -> Option<String> {
        self.island_provider_id
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub fn set_island_provider(&self, value: Option<String>) {
        let normalized = value
            .map(|raw| js_trim(&raw).to_owned())
            .filter(|raw| !raw.is_empty());
        *self
            .island_provider_id
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = normalized;
    }

    pub fn subagent_limits(&self) -> SubagentLimits {
        self.subagent_limits
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub fn subagent_limit_for(&self, profile: &str) -> Option<u8> {
        self.subagent_limits()
            .into_iter()
            .find(|(id, _)| *id == profile)
            .map(|(_, value)| value)
    }

    pub fn set_subagent_limits(&self, value: SubagentLimits) {
        *self
            .subagent_limits
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = value;
    }

    pub fn web_options(&self) -> WebConfig {
        self.web_config
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub fn set_web_options(&self, value: WebConfig) {
        *self
            .web_config
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = value;
    }

    pub fn bot_contributor(&self) -> bool {
        self.bot_contributor_enabled.load(Ordering::SeqCst)
    }

    /// `setBotContributorEnabled(value)`（`git-identity.ts:14`）：
    /// `value === true && HOOKS_DIR.length > 0`，返回生效值。
    pub fn set_bot_contributor(&self, requested: bool) -> bool {
        let enabled = requested && self.git_hooks_dir.is_some();
        self.bot_contributor_enabled
            .store(enabled, Ordering::SeqCst);
        enabled
    }

    /// `MEOWCODE_GIT_HOOKS_DIR` 的构造期快照；`None` 表示独立跑 server（无设置页）。
    pub fn git_hooks_dir(&self) -> Option<&str> {
        self.git_hooks_dir.as_deref()
    }

    pub fn proxy(&self) -> ProxyConfig {
        self.proxy
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// `setProxyConfig(config)`（`proxy.ts:108-120`）：模式非法回落 direct，url 总是 trim。
    pub fn set_proxy(&self, value: ProxyConfig) {
        let mode = if ProxyMode::parse(value.mode.as_str()).is_some() {
            value.mode
        } else {
            ProxyMode::Direct
        };
        let next = ProxyConfig {
            mode,
            url: js_trim(&value.url).to_owned(),
        };
        *self
            .proxy
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = next;
    }

    pub fn instructions_settings(&self) -> InstructionSettings {
        *self
            .instructions
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn set_instructions_settings(&self, value: InstructionSettings) {
        *self
            .instructions
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = value;
    }

    pub fn speech_style(&self) -> SpeechStyle {
        *self
            .speech_style
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn set_speech_style(&self, value: SpeechStyle) {
        *self
            .speech_style
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = value;
    }

    pub fn sandbox(&self) -> SandboxSettings {
        self.sandbox
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// 与 Node 的差别：Node 写的是 exec 层单例本身；这里先落本实例，再镜像给
    /// `meow-sandbox` 的进程级单例，保证工具执行层读到的是同一份值。
    pub fn set_sandbox(&self, value: SandboxSettings) {
        *self
            .sandbox
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = value.clone();
        self.mirror_sandbox_to_exec_value(&value);
    }

    fn mirror_sandbox_to_exec(&self) {
        let value = self.sandbox();
        self.mirror_sandbox_to_exec_value(&value);
    }

    fn mirror_sandbox_to_exec_value(&self, value: &SandboxSettings) {
        if let Ok(json) = serde_json::to_value(value) {
            meow_sandbox::set_sandbox_settings(Some(&json), node_platform());
        }
    }
}

/// `readWebConfigFromEnv()`（`web-search.ts:94-104`）。
fn read_web_config(lookup: &impl Fn(&str) -> Option<String>) -> WebConfig {
    let search = lookup("MEOWCODE_WEB_SEARCH_PROVIDER").unwrap_or_default();
    let fetch = lookup("MEOWCODE_WEB_FETCH_PROVIDER").unwrap_or_default();
    let key = lookup("MEOWCODE_WEB_DEEPSEEK_API_KEY").unwrap_or_default();
    let patch = serde_json::json!({
        "searchProvider": search,
        "fetchProvider": fetch,
        "sendOriginalQuestion": lookup("MEOWCODE_WEB_SEND_ORIGINAL_QUESTION").as_deref() != Some("0"),
        "deepseekApiKey": key,
    });
    normalize_web_config(&WebConfig::default(), Some(&patch))
}

/// `readProxyFromEnv()`（`proxy.ts:91-100`）。
fn read_proxy_config(lookup: &impl Fn(&str) -> Option<String>) -> ProxyConfig {
    let url = lookup("MEOWCODE_PROXY_URL").unwrap_or_default();
    let url = js_trim(&url).to_owned();
    if let Some(mode) = lookup("MEOWCODE_PROXY_MODE").and_then(|raw| ProxyMode::parse(&raw)) {
        return ProxyConfig { mode, url };
    }
    // 只给了地址没给模式：按手动配置处理。
    if url.is_empty() {
        ProxyConfig::default()
    } else {
        ProxyConfig {
            mode: ProxyMode::Manual,
            url,
        }
    }
}

/// `readSandboxSettingsFromEnv()`（`sandbox/policy.ts:57-79`）：
/// `!raw`（未设置或空串）→ 默认；JSON 解析失败 → 默认（Node 另记一行日志）。
fn read_sandbox_settings(lookup: &impl Fn(&str) -> Option<String>) -> SandboxSettings {
    let Some(raw) = lookup("MEOWCODE_SANDBOX").filter(|value| !value.is_empty()) else {
        return default_sandbox_settings();
    };
    match serde_json::from_str::<Value>(&raw) {
        Ok(parsed) => normalize_sandbox_settings(Some(&parsed), node_platform()),
        Err(_) => default_sandbox_settings(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn lookup_from(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect();
        move |key: &str| map.get(key).cloned()
    }

    #[test]
    fn defaults_match_the_node_baseline_without_env() {
        let settings = RuntimeSettings::defaults();
        assert!(settings.memory_enabled());
        assert!(!settings.learning_enabled());
        assert!(!settings.provider_fallback_enabled());
        assert_eq!(settings.aux_provider(), None);
        assert_eq!(settings.island_provider(), None);
        assert!(settings.subagent_limits().is_empty());
        assert_eq!(settings.web_options(), WebConfig::default());
        assert!(!settings.bot_contributor());
        assert_eq!(settings.proxy(), ProxyConfig::default());
        assert_eq!(
            settings.instructions_settings(),
            InstructionSettings::default()
        );
        assert_eq!(settings.speech_style(), SpeechStyle::Normal);
        let sandbox = settings.sandbox();
        assert!(!sandbox.enabled);
        assert_eq!(sandbox.grant_timeout_ms, 120_000);
        assert!(sandbox.allow_temp);
    }

    #[test]
    fn memory_env_prefers_the_new_variable_and_only_false_disables() {
        assert!(
            !RuntimeSettings::from_lookup(lookup_from(&[("MEOWCODE_MEMORY", "0")]))
                .memory_enabled()
        );
        assert!(
            !RuntimeSettings::from_lookup(lookup_from(&[("MEOWCODE_MEMORY", "false")]))
                .memory_enabled()
        );
        assert!(
            RuntimeSettings::from_lookup(lookup_from(&[("MEOWCODE_MEMORY", "")])).memory_enabled()
        );
        // 新变量为空串时仍按「已设置」处理（`??` 不是 `||`）
        assert!(
            RuntimeSettings::from_lookup(lookup_from(&[
                ("MEOWCODE_MEMORY", ""),
                ("MEOWCODE_MEMORY_EXTRACTION", "0"),
            ]))
            .memory_enabled()
        );
        assert!(
            !RuntimeSettings::from_lookup(lookup_from(&[("MEOWCODE_MEMORY_EXTRACTION", "false",)]))
                .memory_enabled()
        );
    }

    #[test]
    fn boolean_env_defaults_are_strict() {
        let on = RuntimeSettings::from_lookup(lookup_from(&[
            ("MEOWCODE_SELF_LEARNING", " TRUE "),
            ("MEOWCODE_PROVIDER_FALLBACK", "on"),
        ]));
        assert!(on.learning_enabled());
        assert!(on.provider_fallback_enabled());
        let off = RuntimeSettings::from_lookup(lookup_from(&[
            ("MEOWCODE_SELF_LEARNING", "yes"),
            ("MEOWCODE_PROVIDER_FALLBACK", "2"),
        ]));
        assert!(!off.learning_enabled());
        assert!(!off.provider_fallback_enabled());
    }

    #[test]
    fn aux_provider_and_limits_come_from_env() {
        let settings = RuntimeSettings::from_lookup(lookup_from(&[
            ("MEOWCODE_AUX_PROVIDER_ID", "  aux  "),
            ("MEOWCODE_ISLAND_PROVIDER_ID", "  island  "),
            (
                "MEOWCODE_AGENT_LIMITS",
                r#"{"standard":7,"minimal":0.5,"complex":42,"other":9}"#,
            ),
        ]));
        assert_eq!(settings.aux_provider().as_deref(), Some("aux"));
        assert_eq!(settings.island_provider().as_deref(), Some("island"));
        assert_eq!(
            settings.subagent_limits(),
            vec![("standard", 7), ("minimal", 1), ("complex", 10)]
        );
        let broken =
            RuntimeSettings::from_lookup(lookup_from(&[("MEOWCODE_AGENT_LIMITS", "not json")]));
        assert!(broken.subagent_limits().is_empty());
    }

    #[test]
    fn normalize_limits_floors_and_clamps() {
        let value = serde_json::json!({
            "standard": 0,
            "minimal": 3.9,
            "complex": 99,
            "extra": 5,
        });
        assert_eq!(
            normalize_subagent_limits(Some(&value)),
            vec![("standard", 1), ("minimal", 3), ("complex", 10)]
        );
        assert!(normalize_subagent_limits(Some(&serde_json::json!([]))).is_empty());
        assert!(normalize_subagent_limits(None).is_empty());
    }

    #[test]
    fn web_config_env_and_patch_alignment() {
        let settings = RuntimeSettings::from_lookup(lookup_from(&[
            ("MEOWCODE_WEB_SEARCH_PROVIDER", "deepseek-search-api"),
            ("MEOWCODE_WEB_FETCH_PROVIDER", "http"),
            ("MEOWCODE_WEB_SEND_ORIGINAL_QUESTION", "0"),
            ("MEOWCODE_WEB_DEEPSEEK_API_KEY", "  sk  "),
        ]));
        let web = settings.web_options();
        assert_eq!(
            web.search_provider,
            WebSearchProviderKind::DeepseekSearchApi
        );
        assert_eq!(web.fetch_provider, WebFetchProviderKind::Http);
        assert!(!web.send_original_question);
        assert_eq!(web.deepseek_api_key, "sk");

        let patch = serde_json::json!({
            "searchProvider": "bogus",
            "fetchProvider": "http",
            "sendOriginalQuestion": true,
            "deepseekApiKey": "   ",
        });
        let next = normalize_web_config(&web, Some(&patch));
        assert_eq!(
            next.search_provider,
            WebSearchProviderKind::DeepseekSearchApi
        );
        assert_eq!(next.fetch_provider, WebFetchProviderKind::Http);
        assert!(next.send_original_question);
        assert_eq!(next.deepseek_api_key, "");
    }

    #[test]
    fn proxy_env_semantics() {
        let manual = RuntimeSettings::from_lookup(lookup_from(&[(
            "MEOWCODE_PROXY_URL",
            "  127.0.0.1:8080  ",
        )]));
        assert_eq!(
            manual.proxy(),
            ProxyConfig {
                mode: ProxyMode::Manual,
                url: "127.0.0.1:8080".to_owned()
            }
        );
        let invalid_mode = RuntimeSettings::from_lookup(lookup_from(&[
            ("MEOWCODE_PROXY_MODE", "bogus"),
            ("MEOWCODE_PROXY_URL", ""),
        ]));
        assert_eq!(invalid_mode.proxy(), ProxyConfig::default());
        let system =
            RuntimeSettings::from_lookup(lookup_from(&[("MEOWCODE_PROXY_MODE", "system")]));
        assert_eq!(
            system.proxy(),
            ProxyConfig {
                mode: ProxyMode::System,
                url: String::new()
            }
        );
    }

    #[test]
    fn instructions_and_speech_align_with_node() {
        let settings = RuntimeSettings::from_lookup(lookup_from(&[
            ("MEOWCODE_INCLUDE_AGENTS_MD", "0"),
            ("MEOWCODE_INCLUDE_CLAUDE_MD", "false"),
            ("MEOWCODE_SPEECH_STYLE", " Tafei "),
        ]));
        assert!(!settings.instructions_settings().include_agents_md);
        // `!== "0"`：只有字面 0 关闭，false 仍然算开。
        assert!(settings.instructions_settings().include_claude_md);
        assert_eq!(settings.speech_style(), SpeechStyle::Tafei);
        assert_eq!(SpeechStyle::parse_lenient(" DAZUI "), SpeechStyle::Dazui);
        assert_eq!(SpeechStyle::parse_lenient("bogus"), SpeechStyle::Normal);
    }

    #[test]
    fn bot_contributor_requires_both_env_and_hooks_dir() {
        let no_hooks =
            RuntimeSettings::from_lookup(lookup_from(&[("MEOWCODE_BOT_CONTRIBUTOR", "1")]));
        assert!(!no_hooks.bot_contributor());
        let with_hooks = RuntimeSettings::from_lookup(lookup_from(&[
            ("MEOWCODE_BOT_CONTRIBUTOR", "1"),
            ("MEOWCODE_GIT_HOOKS_DIR", "  C:\\hooks  "),
        ]));
        assert!(with_hooks.bot_contributor());
        assert_eq!(with_hooks.git_hooks_dir(), Some("C:\\hooks"));
        // `value === true && HOOKS_DIR.length > 0`
        assert!(with_hooks.set_bot_contributor(true));
        assert!(with_hooks.bot_contributor());
    }

    #[test]
    fn sandbox_env_is_normalized_like_node() {
        let json = serde_json::json!({
            "enabled": true,
            "writableRoots": ["C:\\ws"],
            "allowTemp": false,
            "grantTimeoutMs": 5,
            "confirmDelete": true,
        });
        let settings =
            RuntimeSettings::from_lookup(lookup_from(&[("MEOWCODE_SANDBOX", &json.to_string())]));
        let sandbox = settings.sandbox();
        // normalizeSandboxSettings 只在 win32 上保留 enabled。
        assert_eq!(sandbox.enabled, node_platform() == "win32");
        assert_eq!(sandbox.grant_timeout_ms, 10_000);
        assert!(!sandbox.allow_temp);
        assert!(sandbox.confirm_delete);

        let broken = RuntimeSettings::from_lookup(lookup_from(&[("MEOWCODE_SANDBOX", "not json")]));
        assert_eq!(broken.sandbox(), default_sandbox_settings());
    }

    #[test]
    fn setters_round_trip() {
        let settings = RuntimeSettings::defaults();
        settings.set_memory_enabled(false);
        assert!(!settings.memory_enabled());
        settings.set_learning_enabled(true);
        assert!(settings.learning_enabled());
        settings.set_provider_fallback_enabled(true);
        assert!(settings.provider_fallback_enabled());
        settings.set_aux_provider(Some("   ".to_owned()));
        assert_eq!(settings.aux_provider(), None);
        settings.set_aux_provider(Some("  p1 ".to_owned()));
        assert_eq!(settings.aux_provider().as_deref(), Some("p1"));
        settings.set_subagent_limits(vec![("standard", 4)]);
        assert_eq!(settings.subagent_limit_for("standard"), Some(4));
        settings.set_speech_style(SpeechStyle::Dazui);
        assert_eq!(settings.speech_style(), SpeechStyle::Dazui);
        settings.set_instructions_settings(InstructionSettings {
            include_agents_md: false,
            include_claude_md: true,
        });
        assert!(!settings.instructions_settings().include_agents_md);
        settings.set_proxy(ProxyConfig {
            mode: ProxyMode::Manual,
            url: " http://h:1 ".to_owned(),
        });
        assert_eq!(
            settings.proxy(),
            ProxyConfig {
                mode: ProxyMode::Manual,
                url: "http://h:1".to_owned()
            }
        );
    }
}
