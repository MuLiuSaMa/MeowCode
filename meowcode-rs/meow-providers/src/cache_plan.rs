//! 缓存计划：这次请求在哪些位置打 `cache_control`、TTL 是什么。
//!
//! 与 `src/agent/cache-profile.ts` 的 `resolveCachePlan` 逐条对齐。
//!
//! 这是 anthropic 出站链路的第一环（`resolveCachePlan` → `toAnthropicMessages` /
//! `anthropicTools` → `buildBody`），也直接决定缓存前缀——断点位置变一个，命中率就变。

use serde_json::Value;

use crate::hostname_of;

/// Anthropic 官方上限：超过这个数的断点会被服务端静默忽略，不如自己裁掉并记账。
pub const BREAKPOINT_CAP: usize = 4;

/// 实测过真的保留 1h 档的端点。纪律：只放**实测**过的——1h 的写入溢价是 2×（5m 是 1.25×），
/// 发错端点既多付钱又可能被拒。没进这张表的端点，即便用户显式选了 1h，也只按 5m 处理。
const MEASURED_1H_HOSTS: [&str; 1] = ["api.anthropic.com"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Breakpoint {
    Tools,
    System0,
    System1,
    Anchor,
    Tail,
}

impl Breakpoint {
    fn as_str(self) -> &'static str {
        match self {
            Self::Tools => "tools",
            Self::System0 => "system0",
            Self::System1 => "system1",
            Self::Anchor => "anchor",
            Self::Tail => "tail",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheProfile {
    AnthropicNative,
    Qwen,
    AnthropicGateway,
    None,
}

impl CacheProfile {
    fn as_str(self) -> &'static str {
        match self {
            Self::AnthropicNative => "anthropic-native",
            Self::Qwen => "qwen",
            Self::AnthropicGateway => "anthropic-gateway",
            Self::None => "none",
        }
    }

    /// 各画像的断点序：越靠前越重要，超限时从尾部丢弃。
    fn breakpoints(self) -> Vec<Breakpoint> {
        match self {
            // tools 末位 + instructions + 最后一个真实 user + 尾条。
            // 不给 system[0] 单独打点：它只多缓存几百 token，却占掉一个宝贵的 messages 断点。
            Self::AnthropicNative | Self::AnthropicGateway => {
                vec![
                    Breakpoint::Tools,
                    Breakpoint::System1,
                    Breakpoint::Anchor,
                    Breakpoint::Tail,
                ]
            }
            // Qwen 不认 tools 断点：只留稳定前缀（system）与尾条
            Self::Qwen => vec![Breakpoint::System0, Breakpoint::Tail],
            Self::None => Vec::new(),
        }
    }
}

/// 网关降级档：system 首块 + 尾条。
///
/// 注意不是「把满额列表截断」——截断会先丢掉 anchor 与 tail，留下 tools+system1，
/// 那等于只缓存了稳定前缀、把整段对话排除在缓存外，比不降级还差。
fn gateway_minimal_breakpoints() -> Vec<Breakpoint> {
    vec![Breakpoint::System0, Breakpoint::Tail]
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachePlan {
    pub profile: CacheProfile,
    pub protocol: String,
    /// Anthropic 系实际生效的断点 TTL；5m 不发字段（官方默认）
    pub ttl: &'static str,
    /// 是否应该打 cache_control（false = 完全不打）
    pub enabled: bool,
    /// 裁剪后的断点列表，长度恒 <= BREAKPOINT_CAP
    pub breakpoints: Vec<Breakpoint>,
    /// 被 cap 裁掉的断点数量（诊断日志用；正常画像不会超）
    pub dropped: usize,
    /// OpenAI Responses：`prompt_cache_retention`（仅官方端点 + 白名单模型）
    pub retention: Option<&'static str>,
}

impl CachePlan {
    /// 计划里是否有某个断点（协议层每次打点前问一次，避免硬编码位置）。
    pub fn has_breakpoint(&self, breakpoint: Breakpoint) -> bool {
        self.enabled && self.breakpoints.contains(&breakpoint)
    }

    /// 断点的 `cache_control` 值：未启用时完全不发字段；1h 才带 `ttl`（5m 是官方默认，不发）。
    pub fn cache_control(&self) -> Option<Value> {
        if !self.enabled {
            return None;
        }
        Some(if self.ttl == "1h" {
            serde_json::json!({ "type": "ephemeral", "ttl": "1h" })
        } else {
            serde_json::json!({ "type": "ephemeral" })
        })
    }

    /// `cacheTag`：`{ cache_control: … }`，没有就 None。
    pub fn cache_tag(&self) -> Option<Value> {
        self.cache_control()
            .map(|control| serde_json::json!({ "cache_control": control }))
    }

    /// 序列化成 Node 的 `CachePlan` 形状（键序与类型字面量一致）。
    pub fn to_json(&self) -> Value {
        let mut map = serde_json::Map::new();
        map.insert(
            "profile".to_owned(),
            Value::String(self.profile.as_str().to_owned()),
        );
        map.insert("protocol".to_owned(), Value::String(self.protocol.clone()));
        map.insert("ttl".to_owned(), Value::String(self.ttl.to_owned()));
        map.insert("enabled".to_owned(), Value::Bool(self.enabled));
        map.insert(
            "breakpoints".to_owned(),
            Value::Array(
                self.breakpoints
                    .iter()
                    .map(|b| Value::String(b.as_str().to_owned()))
                    .collect(),
            ),
        );
        map.insert("dropped".to_owned(), Value::from(self.dropped));
        if let Some(retention) = self.retention {
            map.insert("retention".to_owned(), Value::String(retention.to_owned()));
        }
        Value::Object(map)
    }
}

/// OpenAI 官方端点里支持 24h 保留的模型（保守白名单，宁可不发）。
fn supports_long_retention(model: &str) -> bool {
    let model = model.to_lowercase();
    model.starts_with("gpt-5")
        || model.starts_with("gpt-4.1")
        || model.starts_with("o3")
        || model.starts_with("o4")
}

/// 解析这次会话实际要发的 TTL。
///
/// 只在「能打断点的原生画像 + 实测过的端点」上才谈 1h；Qwen 与未知兼容网关连
/// `cache_control` 都可能不认，一律回落 5m（不发字段）。
///
/// `auto` 的判据是**谁在驱动这个会话**：只有人驱动的会话才有 5–60 分钟的空档去吃冷重写；
/// 子代理/批量是连续打点，给它 1h 只是多付写入溢价。未盖章 pace 的辅助请求按 5m。
fn resolve_cache_ttl(provider: &Value, profile: CacheProfile, host: &str) -> &'static str {
    let wanted = provider
        .get("cacheTtl")
        .and_then(Value::as_str)
        .unwrap_or("auto");
    if wanted == "5m" {
        return "5m";
    }
    if profile != CacheProfile::AnthropicNative {
        return "5m";
    }
    if !MEASURED_1H_HOSTS.contains(&host) {
        return "5m";
    }
    if wanted == "1h" {
        return "1h";
    }
    if provider.get("pace").and_then(Value::as_str) == Some("interactive") {
        "1h"
    } else {
        "5m"
    }
}

fn finalize(
    profile: CacheProfile,
    protocol: &str,
    ttl: &'static str,
    retention: Option<&'static str>,
    breakpoints_override: Option<Vec<Breakpoint>>,
) -> CachePlan {
    let wanted = breakpoints_override.unwrap_or_else(|| profile.breakpoints());
    let breakpoints: Vec<Breakpoint> = wanted.iter().copied().take(BREAKPOINT_CAP).collect();
    CachePlan {
        profile,
        protocol: protocol.to_owned(),
        ttl,
        enabled: !breakpoints.is_empty(),
        dropped: wanted.len().saturating_sub(breakpoints.len()),
        breakpoints,
        retention,
    }
}

/// `resolveCachePlan`。
///
/// `gateway_minimal`：该 provider 是否已降级到 2 断点档（Node 侧是模块级的
/// `gatewayMinimalProviders` 记忆；被 400 拒过断点后永久记住，只降不升）。
pub fn resolve_cache_plan(provider: &Value, gateway_minimal: bool) -> CachePlan {
    let protocol = provider
        .get("protocol")
        .and_then(Value::as_str)
        .unwrap_or("openai-chat-completions");
    let host = hostname_of(
        provider
            .get("baseUrl")
            .and_then(Value::as_str)
            .unwrap_or_default(),
    );
    let model = provider
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_lowercase();

    if protocol == "anthropic-messages" {
        let profile = if host.is_empty() {
            CacheProfile::None
        } else if host == "api.anthropic.com" || model.contains("claude") {
            CacheProfile::AnthropicNative
        } else if host.contains("dashscope")
            || host.contains("aliyuncs")
            || host.contains("qwen")
            || model.contains("qwen")
            || model.contains("qwq")
        {
            CacheProfile::Qwen
        } else {
            CacheProfile::AnthropicGateway
        };
        // 网关被拒过就换降级断点表：只影响断点位置，不影响 TTL 判定
        let override_breakpoints = (profile == CacheProfile::AnthropicGateway && gateway_minimal)
            .then(gateway_minimal_breakpoints);
        return finalize(
            profile,
            protocol,
            resolve_cache_ttl(provider, profile, &host),
            None,
            override_breakpoints,
        );
    }

    if protocol == "openai-responses" {
        // Responses 没有显式断点：缓存命中靠 prompt_cache_key + 服务端自动分片。
        // retention 只在官方端点 + 白名单模型下发（第三方网关不认这个字段）。
        let retention =
            (host == "api.openai.com" && supports_long_retention(&model)).then_some("24h");
        return finalize(CacheProfile::None, protocol, "5m", retention, None);
    }

    // chat completions：OpenAI/DeepSeek 都是自动前缀缓存，没有可打的断点
    finalize(CacheProfile::None, protocol, "5m", None, None)
}

/// `isOneShotRequest`：这次写入的缓存没有任何后续请求能读回。
///
/// 判据：无工具、无 assistant/tool 轮、user 轮 ≤1。标题、工具纪要、提交信息都符合这个形状；
/// 给它们打断点只买到一次 1.25x（5m）/ 2x（1h）的写入，永远收不回来。
///
/// 压缩摘要的「复用主前缀」请求不在此列：它带完整工具目录且对话里有多轮 user。
pub fn is_one_shot_request(messages: &[Value], tools: &[Value]) -> bool {
    if !tools.is_empty() {
        return false;
    }
    let mut user_count = 0usize;
    for message in messages {
        match message.get("role").and_then(Value::as_str) {
            Some("assistant") | Some("tool") => return false,
            Some("user") => user_count += 1,
            _ => {}
        }
    }
    user_count <= 1
}

/// `withoutCacheWrites`：关掉画像里的全部写入（一次性请求用）。
///
/// 保留 profile 供诊断，但不发任何标记 —— `retention` 一并剥掉。
pub fn without_cache_writes(plan: &CachePlan) -> CachePlan {
    CachePlan {
        enabled: false,
        breakpoints: Vec::new(),
        dropped: 0,
        retention: None,
        ..plan.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn anthropic_native_gets_four_breakpoints() {
        let plan = resolve_cache_plan(
            &json!({ "protocol": "anthropic-messages", "baseUrl": "https://api.anthropic.com", "model": "claude-sonnet-4-5" }),
            false,
        );
        assert_eq!(plan.profile, CacheProfile::AnthropicNative);
        assert_eq!(plan.breakpoints.len(), 4);
        assert!(plan.enabled);
        assert_eq!(plan.dropped, 0);
        assert_eq!(plan.ttl, "5m");
    }

    #[test]
    fn a_claude_model_on_any_host_is_native() {
        let plan = resolve_cache_plan(
            &json!({ "protocol": "anthropic-messages", "baseUrl": "https://gateway.example.com", "model": "claude-3-5" }),
            false,
        );
        assert_eq!(plan.profile, CacheProfile::AnthropicNative);
    }

    #[test]
    fn qwen_is_detected_by_host_or_model() {
        for provider in [
            json!({ "protocol": "anthropic-messages", "baseUrl": "https://dashscope.aliyuncs.com", "model": "x" }),
            json!({ "protocol": "anthropic-messages", "baseUrl": "https://gw.example.com", "model": "qwen3-max" }),
            json!({ "protocol": "anthropic-messages", "baseUrl": "https://gw.example.com", "model": "qwq-32b" }),
        ] {
            assert_eq!(
                resolve_cache_plan(&provider, false).profile,
                CacheProfile::Qwen
            );
        }
    }

    #[test]
    fn an_unknown_anthropic_host_is_a_gateway_and_degrades_to_two() {
        let provider = json!({
            "protocol": "anthropic-messages",
            "baseUrl": "https://one-api.example.com",
            "model": "some-model",
            "id": "gw",
        });
        let full = resolve_cache_plan(&provider, false);
        assert_eq!(full.profile, CacheProfile::AnthropicGateway);
        assert_eq!(full.breakpoints.len(), 4);

        let degraded = resolve_cache_plan(&provider, true);
        assert_eq!(degraded.profile, CacheProfile::AnthropicGateway);
        // 降级必须换一张断点表，而不是截断满额列表
        assert_eq!(
            degraded.breakpoints,
            vec![Breakpoint::System0, Breakpoint::Tail]
        );
    }

    #[test]
    fn an_unparseable_base_url_disables_caching_entirely() {
        let plan = resolve_cache_plan(
            &json!({ "protocol": "anthropic-messages", "baseUrl": "not a url", "model": "x" }),
            false,
        );
        assert_eq!(plan.profile, CacheProfile::None);
        assert!(!plan.enabled);
    }

    #[test]
    fn one_hour_ttl_needs_native_profile_a_measured_host_and_an_interactive_pace() {
        let native = |extra: serde_json::Value| {
            let mut provider = json!({
                "protocol": "anthropic-messages",
                "baseUrl": "https://api.anthropic.com",
                "model": "claude-sonnet-4-5",
            });
            for (key, value) in extra.as_object().unwrap() {
                provider[key.clone()] = value.clone();
            }
            provider
        };
        // 显式 1h
        assert_eq!(
            resolve_cache_plan(&native(json!({"cacheTtl": "1h"})), false).ttl,
            "1h"
        );
        // auto + 人驱动
        assert_eq!(
            resolve_cache_plan(&native(json!({"pace": "interactive"})), false).ttl,
            "1h"
        );
        // auto + 未盖章：最保守档
        assert_eq!(resolve_cache_plan(&native(json!({})), false).ttl, "5m");
        // 显式 5m
        assert_eq!(
            resolve_cache_plan(&native(json!({"cacheTtl": "5m"})), false).ttl,
            "5m"
        );
        // 非实测端点：即便显式 1h 也回落
        let gateway = json!({
            "protocol": "anthropic-messages",
            "baseUrl": "https://gw.example.com",
            "model": "claude-x",
            "cacheTtl": "1h",
        });
        assert_eq!(resolve_cache_plan(&gateway, false).ttl, "5m");
    }

    #[test]
    fn responses_retention_only_on_official_openai_with_whitelisted_models() {
        for (model, expected) in [
            ("gpt-5", Some("24h")),
            ("gpt-4.1-mini", Some("24h")),
            ("o3", Some("24h")),
            ("o4-mini", Some("24h")),
            ("gpt-4o", None),
            ("claude-x", None),
        ] {
            let plan = resolve_cache_plan(
                &json!({ "protocol": "openai-responses", "baseUrl": "https://api.openai.com/v1", "model": model }),
                false,
            );
            assert_eq!(plan.retention, expected, "{model}");
        }
        // 第三方端点：不发
        let third = resolve_cache_plan(
            &json!({ "protocol": "openai-responses", "baseUrl": "https://gw.example.com", "model": "gpt-5" }),
            false,
        );
        assert_eq!(third.retention, None);
    }

    #[test]
    fn chat_completions_has_no_breakpoints() {
        let plan = resolve_cache_plan(
            &json!({ "protocol": "openai-chat-completions", "baseUrl": "https://api.openai.com/v1", "model": "gpt-5" }),
            false,
        );
        assert!(!plan.enabled);
        assert!(plan.breakpoints.is_empty());
        assert_eq!(plan.ttl, "5m");
    }

    #[test]
    fn serializes_to_the_node_shape_with_retention_omitted_when_absent() {
        let plan = resolve_cache_plan(
            &json!({ "protocol": "anthropic-messages", "baseUrl": "https://api.anthropic.com", "model": "claude-x" }),
            false,
        );
        let json = plan.to_json();
        assert_eq!(json["profile"], "anthropic-native");
        assert_eq!(json["ttl"], "5m");
        assert_eq!(json["enabled"], true);
        assert_eq!(json["dropped"], 0);
        assert_eq!(json["breakpoints"][0], "tools");
        // retention 缺省不出现（不是 null）
        assert!(json.get("retention").is_none());
    }
}
