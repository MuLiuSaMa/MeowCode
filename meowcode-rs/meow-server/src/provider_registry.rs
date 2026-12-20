//! 进程内的服务商表（Node `server.ts` 的模块级 `providers` / `runtime.providersConfig`）。
//!
//! 启动时从 `MEOWCODE_PROVIDERS`（JSON 数组）与 `MEOWCODE_PROVIDER_ID` 播种，之后
//! `PUT /config/providers` 可以整表热替换——这是「设置页切模型立刻生效」的唯一状态源。
//! 其它模块（回合、`/session/context`、`/session/model`、`/git/commit-message`、
//! 辅助任务）都必须经 [`providers`] / [`active_provider`] 读，别再各自去读环境变量，
//! 否则热替换只对一条路径生效。
//!
//! 与 Node 的口径：
//! - 激活项的选择顺序照抄 `activeProvider()`：配置项（未停用）→ 第一个启用的 → 配置项本身
//!   → 第一项。`replace` 里 Node 用 `runtime.replaceProviders(providers, nextActiveId)`，
//!   传了合法 id 就采纳，找不到时运行时会回退到同一套顺序，所以这里存下 id 再按顺序解析。
//! - 停用判定是 `enabled !== false`（缺省算启用），不是真值判定。
//! - `MEOWCODE_PROVIDER_ID` 只在**播种**时读一次：Node 的 `providers` 变量也是启动时定下的。

use std::sync::{Arc, OnceLock, RwLock};

use serde_json::Value;

#[derive(Debug, Default, Clone)]
pub struct Registry {
    providers: Vec<Value>,
    /// 显式选择的激活项 id（`PUT /config/providers` 的 `providerId`）
    active_id: Option<String>,
    /// 播种时的环境变量快照：值变了就视为「新的启动」重新播种。
    ///
    /// 生产里 env 不会变，这层只花一次 getenv；但测试是同一个进程里逐用例改 env 的，
    /// 不重新播种就会出现「用例 B 拿到用例 A 的服务商表」这种串味。
    env_snapshot: String,
}

/// Node 的 `MAGPIE_PROVIDER_PREFIX`（`server.ts:249`）。
const MAGPIE_PROVIDER_PREFIX: &str = "magpie/";

impl Registry {
    fn env_snapshot() -> String {
        let providers = std::env::var("MEOWCODE_PROVIDERS").unwrap_or_default();
        let active = std::env::var("MEOWCODE_PROVIDER_ID").unwrap_or_default();
        let magpie = std::env::var("MEOWCODE_MAGPIE_FILE").unwrap_or_default();
        let prefs = std::env::var("MEOWCODE_PROVIDER_PREFS").unwrap_or_default();
        format!("{providers}\u{0}{active}\u{0}{magpie}\u{0}{prefs}")
    }

    /// 当前环境与播种时不一致就重播（只可能发生在测试进程里）。
    fn sync(&mut self) {
        let snapshot = Self::env_snapshot();
        if snapshot != self.env_snapshot {
            *self = Self::seeded();
        }
    }
}

impl Registry {
    fn seeded() -> Self {
        let raw = std::env::var("MEOWCODE_PROVIDERS").unwrap_or_default();
        let mut providers = serde_json::from_str::<Value>(&raw)
            .ok()
            .and_then(|value| value.as_array().cloned())
            .unwrap_or_default();
        // magpie 的模型走文件（env 有 32767 上限）：Node 启动时把覆盖层并进服务商表
        // （`readProvidersFromEnv`，server.ts:329-343），同 id 以覆盖层为准。
        let magpie = read_magpie_providers();
        if !magpie.is_empty() {
            let ids: Vec<&str> = magpie.iter().filter_map(id_of).collect();
            providers.retain(|provider| !ids.contains(&id_of(provider).unwrap_or_default()));
            providers.extend(magpie);
        }
        let configured = std::env::var("MEOWCODE_PROVIDER_ID").unwrap_or_default();
        let active_id = providers
            .iter()
            .any(|provider| id_of(provider) == Some(configured.as_str()))
            .then(|| configured.clone())
            .or_else(|| Some(configured).filter(|id| !id.is_empty()));
        Self {
            providers,
            active_id,
            env_snapshot: Self::env_snapshot(),
        }
    }
}

/// Node 的 `ProviderConfig.id`：只有字符串算数。
fn id_of(provider: &Value) -> Option<&str> {
    provider.get("id").and_then(Value::as_str)
}

fn is_enabled(provider: &Value) -> bool {
    provider.get("enabled").and_then(Value::as_bool) != Some(false)
}

/// `readMagpieProviders()`（`server.ts:267-325`）：读覆盖层文件并映射成服务商记录。
///
/// 只认 `magpie/` 前缀、回环 `baseUrl`、非空 `model`；同 id 先到先得。`reasoningEffort`
/// 取 `MEOWCODE_PROVIDER_PREFS[id]`（桌面端只把思考强度写进 prefs）。
fn read_magpie_providers() -> Vec<Value> {
    let Ok(file) = std::env::var("MEOWCODE_MAGPIE_FILE") else {
        return Vec::new();
    };
    if file.trim().is_empty() {
        return Vec::new();
    }
    let Ok(raw) = std::fs::read_to_string(&file) else {
        return Vec::new();
    };
    let Ok(document) = serde_json::from_str::<Value>(&raw) else {
        return Vec::new();
    };
    if !document.is_object() {
        return Vec::new();
    }
    let Some(list) = document.get("providers").and_then(Value::as_array) else {
        return Vec::new();
    };
    let prefs: Value = std::env::var("MEOWCODE_PROVIDER_PREFS")
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| Value::Object(Default::default()));
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for item in list {
        let Some(record) = item.as_object() else {
            continue;
        };
        let id = record
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default();
        let model = record
            .get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default();
        let base_url = record
            .get("baseUrl")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default();
        if !id.starts_with(MAGPIE_PROVIDER_PREFIX)
            || !seen.insert(id.to_owned())
            || model.is_empty()
            || !is_loopback_url(base_url)
        {
            continue;
        }
        // 保留原数字的字面形态（整数别变成 `200000.0`，请求体与 Node 才逐字节一致）
        let positive = |key: &str| {
            record
                .get(key)
                .filter(|value| value.as_f64().is_some_and(|number| number > 0.0))
                .cloned()
        };
        let modalities: Vec<Value> = record
            .get("inputModalities")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .filter(|item| matches!(*item, "text" | "image" | "pdf"))
                    .map(Value::from)
                    .collect()
            })
            .unwrap_or_default();
        let mut provider = serde_json::Map::new();
        provider.insert("id".to_owned(), Value::from(id));
        provider.insert(
            "name".to_owned(),
            Value::from(
                record
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|name| !name.is_empty())
                    .unwrap_or("Magpie"),
            ),
        );
        provider.insert("baseUrl".to_owned(), Value::from(base_url));
        provider.insert("model".to_owned(), Value::from(model));
        if let Some(display) = record.get("displayName").and_then(Value::as_str) {
            provider.insert("displayName".to_owned(), Value::from(display));
        }
        provider.insert(
            "protocol".to_owned(),
            Value::from("openai-chat-completions"),
        );
        if let Some(value) = positive("contextWindow") {
            provider.insert("contextWindow".to_owned(), value);
        }
        if let Some(value) = positive("maxTokens") {
            provider.insert("maxTokens".to_owned(), value);
        }
        if !modalities.is_empty() {
            provider.insert("inputModalities".to_owned(), Value::Array(modalities));
        }
        provider.insert("authStyle".to_owned(), Value::from("none"));
        if let Some(headers) = magpie_headers(record.get("extraHeaders")) {
            provider.insert("extraHeaders".to_owned(), headers);
        }
        provider.insert(
            "enabled".to_owned(),
            Value::Bool(record.get("enabled").and_then(Value::as_bool) != Some(false)),
        );
        let reasoning = prefs
            .get(id)
            .and_then(|entry| entry.get("reasoningEffort"))
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty());
        if let Some(value) = reasoning {
            provider.insert("reasoningEffort".to_owned(), Value::from(value));
        }
        out.push(Value::Object(provider));
    }
    out
}

/// `MAGPIE_LOOPBACK_URL`（`server.ts:251`）：`^https?://(127.0.0.1|localhost|\[::1\])(:\d+)?(/|$)`。
fn is_loopback_url(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    let rest = lower
        .strip_prefix("http://")
        .or_else(|| lower.strip_prefix("https://"));
    let Some(rest) = rest else {
        return false;
    };
    let host_end = rest.find(['/', ':']).unwrap_or(rest.len());
    if !matches!(&rest[..host_end], "127.0.0.1" | "localhost" | "[::1]") {
        return false;
    }
    let tail = &rest[host_end..];
    if let Some(port) = tail.strip_prefix(':') {
        let digits = port.chars().take_while(char::is_ascii_digit).count();
        if digits == 0 {
            return false;
        }
        let after = &port[digits..];
        return after.is_empty() || after.starts_with('/');
    }
    tail.is_empty() || tail.starts_with('/')
}

/// `magpieHeaders()`（`server.ts:253-261`）：只留字符串值，换行压成空格并 trim。
fn magpie_headers(raw: Option<&Value>) -> Option<Value> {
    let record = raw?.as_object()?;
    let mut out = serde_json::Map::new();
    for (key, value) in record {
        if key.is_empty() {
            continue;
        }
        let Some(value) = value.as_str() else {
            continue;
        };
        let mut cleaned = String::with_capacity(value.len());
        let mut in_break = false;
        for ch in value.chars() {
            if ch == '\r' || ch == '\n' {
                if !in_break {
                    cleaned.push(' ');
                    in_break = true;
                }
            } else {
                cleaned.push(ch);
                in_break = false;
            }
        }
        let cleaned = meow_store::js::trim_js(&cleaned).to_owned();
        out.insert(key.clone(), Value::from(cleaned));
    }
    (!out.is_empty()).then_some(Value::Object(out))
}

fn registry() -> &'static RwLock<Registry> {
    static REGISTRY: OnceLock<Arc<RwLock<Registry>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Arc::new(RwLock::new(Registry::seeded())))
}

/// 服务商表快照（整表克隆；调用方都是每请求一次，不做细粒度锁）。
pub fn providers() -> Vec<Value> {
    let mut state = registry()
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    state.sync();
    state.providers.clone()
}

/// 强制按当前环境重新播种。
///
/// 生产里只在进程启动时用得到一次（由 [`providers`] 惰性完成）；测试用它模拟「新进程」，
/// 否则同一个测试二进制里前一个用例的 `PUT /session/model` 会漏到后一个用例。
pub fn reseed_from_env() {
    let mut state = registry()
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *state = Registry::seeded();
}

/// 显式选择的激活项 id（可能不在表里，调用方按 [`active_provider`] 的顺序解析）。
pub fn active_id() -> Option<String> {
    registry()
        .read()
        .ok()
        .and_then(|state| state.active_id.clone())
}

/// 工具结果能否带图片：只看模型是否声明了 `image` 模态
/// （对齐 Node `toolVisionEnabled()`）。
pub fn accepts_images(provider: Option<&Value>) -> bool {
    provider
        .and_then(|provider| provider.get("inputModalities"))
        .and_then(Value::as_array)
        .is_some_and(|list| list.iter().any(|item| item == "image"))
}

/// 工具结果能否带 PDF 文档块：模型声明了 `pdf` 模态，且协议能承载
/// （chat completions 没有可移植的 file 块；对齐 Node `toolPdfEnabled()`）。
pub fn accepts_pdf(provider: Option<&Value>) -> bool {
    let Some(provider) = provider else {
        return false;
    };
    let has_pdf = provider
        .get("inputModalities")
        .and_then(Value::as_array)
        .is_some_and(|list| list.iter().any(|item| item == "pdf"));
    let protocol = provider
        .get("protocol")
        .and_then(Value::as_str)
        .unwrap_or("openai-chat-completions");
    has_pdf && protocol != "openai-chat-completions"
}

/// 激活项：`activeProvider()` 的选择顺序，逐条对齐 Node。
pub fn active_provider() -> Option<Value> {
    let providers = providers();
    let configured = active_id();
    let configured = providers
        .iter()
        .find(|provider| id_of(provider) == configured.as_deref());
    configured
        .filter(|provider| is_enabled(provider))
        .or_else(|| providers.iter().find(|provider| is_enabled(provider)))
        .or(configured)
        .or_else(|| providers.first())
        .cloned()
}

/// `PUT /config/providers`：整表替换 + 新的激活项。
///
/// `active` 为空串等价于「没有指定」（Node 里 `nextActiveId || undefined`），此时保留旧选择；
/// 旧选择不在新表里也没关系，[`active_provider`] 会按顺序回退。
pub fn replace(providers: Vec<Value>, active: Option<String>) {
    let mut state = registry()
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    state.sync();
    state.providers = providers;
    if let Some(active) = active.filter(|id| !id.is_empty()) {
        state.active_id = Some(active);
    }
}

/// `planFallbacks(providers, activeId, maxHops, explicitIds)`：故障转移链（不含当前项）。
///
/// 只看启用的项；`explicit_ids` 给了就按它排序（去重、跳过当前项），否则按表顺序。
/// 最多 `max_hops` 项（`Math.max(0, maxHops)`）。
pub fn plan_fallbacks(providers: &[Value], active_id: &str, max_hops: usize) -> Vec<Value> {
    let enabled = providers
        .iter()
        .filter(|provider| is_enabled(provider))
        .collect::<Vec<_>>();
    let explicit: Option<Vec<&str>> = providers
        .iter()
        .find(|provider| id_of(provider) == Some(active_id))
        .and_then(|provider| provider.get("fallbackIds"))
        .and_then(Value::as_array)
        .map(|ids| ids.iter().filter_map(Value::as_str).collect::<Vec<_>>());
    let ordered: Vec<&&Value> = match explicit.as_ref().filter(|ids| !ids.is_empty()) {
        Some(ids) => ids
            .iter()
            .filter_map(|id| enabled.iter().find(|provider| id_of(provider) == Some(*id)))
            .filter(|provider| id_of(provider) != Some(active_id))
            .collect(),
        None => enabled
            .iter()
            .filter(|provider| id_of(provider) != Some(active_id))
            .collect(),
    };
    let mut seen: Vec<&str> = vec![active_id];
    let mut chain: Vec<Value> = Vec::new();
    for provider in ordered {
        let Some(id) = id_of(provider) else { continue };
        if seen.contains(&id) {
            continue;
        }
        seen.push(id);
        chain.push((*provider).clone());
        if chain.len() >= max_hops {
            break;
        }
    }
    chain
}

/// Node `provider-fallback.ts` 的 `MAX_FALLBACK_HOPS`。
pub const MAX_FALLBACK_HOPS: usize = 2;

/// 测试用：把注册表恢复成「未初始化」并清空。
#[cfg(test)]
pub(crate) fn reset_for_test(providers: Vec<Value>, active: Option<String>) {
    let mut state = registry()
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    state.providers = providers;
    state.active_id = active;
    state.env_snapshot = Registry::env_snapshot();
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 注册表是进程级全局状态：同一测试二进制里两条用例并行会互相覆盖。
    static REGISTRY_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn provider(id: &str, enabled: Option<bool>) -> Value {
        match enabled {
            Some(enabled) => serde_json::json!({ "id": id, "enabled": enabled }),
            None => serde_json::json!({ "id": id }),
        }
    }

    #[test]
    fn active_falls_back_in_the_node_order() {
        let _guard = REGISTRY_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        reset_for_test(
            vec![provider("a", Some(false)), provider("b", None)],
            Some("a".into()),
        );
        // 配置项被停用 → 第一个启用的
        assert_eq!(active_provider().unwrap()["id"], "b");
        // 配置项不在表里 → 第一个启用的
        reset_for_test(
            vec![provider("a", None), provider("b", None)],
            Some("zz".into()),
        );
        assert_eq!(active_provider().unwrap()["id"], "a");
        // 全都停用 → 回退到配置项本身
        reset_for_test(
            vec![provider("a", Some(false)), provider("b", Some(false))],
            Some("a".into()),
        );
        assert_eq!(active_provider().unwrap()["id"], "a");
        // 没有 id 也仍然有兜底
        reset_for_test(vec![provider("a", Some(false))], None);
        assert_eq!(active_provider().unwrap()["id"], "a");
    }

    #[test]
    fn replace_keeps_the_old_selection_when_active_is_blank() {
        let _guard = REGISTRY_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        reset_for_test(vec![provider("a", None)], Some("a".into()));
        replace(
            vec![provider("b", None), provider("a", None)],
            Some(String::new()),
        );
        assert_eq!(active_id().as_deref(), Some("a"));
        assert_eq!(active_provider().unwrap()["id"], "a");
        replace(
            vec![provider("a", None), provider("b", None)],
            Some("b".into()),
        );
        assert_eq!(active_provider().unwrap()["id"], "b");
    }

    #[test]
    fn fallback_chain_uses_explicit_ids_then_table_order() {
        let providers = vec![
            serde_json::json!({ "id": "main", "fallbackIds": ["c", "b", "missing"] }),
            provider("b", None),
            provider("c", Some(false)),
            provider("d", None),
        ];
        let chain = plan_fallbacks(&providers, "main", MAX_FALLBACK_HOPS);
        // c 被停用跳过；b 之后达到 2 跳上限
        assert_eq!(
            chain
                .iter()
                .map(|p| p["id"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec!["b"]
        );
        let chain = plan_fallbacks(&providers, "b", MAX_FALLBACK_HOPS);
        // b 没有 fallbackIds → 按表顺序，跳过自己与停用项
        assert_eq!(
            chain
                .iter()
                .map(|p| p["id"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec!["main", "d"]
        );
        // Node 是先 push 再比上限，所以 maxHops = 0 仍然给一项（不是空链）
        assert_eq!(
            plan_fallbacks(&providers, "b", 0)
                .iter()
                .map(|p| p["id"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec!["main"]
        );
    }
}
