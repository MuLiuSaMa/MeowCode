//! 前缀基线与 usage 归因的状态机（↔ `runtime.ts` 的 `noteRequestStart` /
//! `rebaseRequestMeta` 与 `recordUsage` 里的那段诊断）。
//!
//! 为什么状态在这层而不是 `meow-context`：`diffPrefix` / `classifyCache` 是无状态的
//! 纯函数，但「跟谁比」本身是有状态的 —— 基线按**会话 × provider**分开存、写入即
//! 视为最近使用、切会话保留而当前请求作废。把这套记账和 `console.warn` 之外的行为
//! 收在一起，调用方（`meow-core`）只需要在请求前、hook 改写后、usage 事件里各调一次。

use std::collections::HashMap;

use meow_context::cache_diagnostics::{
    ApiFormat, CacheObservation, CacheOptions, CacheState, CacheTtl, CacheVerdict, classify_cache,
    resolve_min_cacheable_tokens,
};
use meow_context::js;
use meow_context::prefix::{PrefixSnapshot, diff_prefix, prefix_change_segments};
use serde_json::Value;

use crate::snapshot::{
    RequestInput, RequestPrefix, build_request_key, build_snapshot, system_texts,
};

/// 前缀基线条数上限（↔ `runtime.ts` 的 `PREFIX_META_LIMIT`）。
///
/// 长驻进程里会话会越开越多，保留最近 16 条足够覆盖「来回切几个会话」的常用场景。
pub const PREFIX_META_LIMIT: usize = 16;

/// hook 改写导致基线重写时记的段名（↔ `rebaseRequestMeta` 的 `["plugin_rewrite"]`）。
///
/// 单独起名而不是复用 `tools` / `system[i]`：被插件改写的请求在诊断上要能与
/// 「我们自己改了前缀」区分开，UI 的 rebuilds 计数也能按它单独分桶。
pub const PLUGIN_REWRITE_SEGMENT: &str = "plugin_rewrite";

/// 一条基线：上一轮的前缀键、时间、快照。
#[derive(Debug, Clone)]
struct BaselineEntry {
    key: String,
    at: f64,
    snapshot: PrefixSnapshot,
}

/// 当前请求（↔ `runtime.ts` 的 `currentRequest`）。
#[derive(Debug, Clone)]
struct CurrentRequest {
    session_id: String,
    provider_id: String,
    key: String,
    same_prefix: bool,
    had_previous: bool,
    idle_ms: f64,
    changed_segments: Vec<String>,
}

/// 基线存储键（↔ `requestMetaKey`）。
///
/// 按「会话 × provider」而不是只按 provider：缓存分片本来就是会话 × provider 粒度，
/// 单键会让切会话后的第一笔请求必然与上一个会话的前缀比对 → 恒判 `prefix_changed`。
fn baseline_key(session_id: &str, provider_id: &str) -> String {
    format!("{session_id}:{provider_id}")
}

/// 前缀缓存诊断的跨轮状态。
#[derive(Debug, Default)]
pub struct CacheDiagnostics {
    /// 插入序即最近使用序（↔ `Map` 的 delete + set）；容量由 [`PREFIX_META_LIMIT`] 兜住。
    baseline: Vec<(String, BaselineEntry)>,
    current: Option<CurrentRequest>,
    /// 已上报过的状态（↔ `emittedCacheStates`）：状态没变就不重复给 reason。
    emitted: HashMap<String, CacheState>,
    /// 下一次前缀变化的原因（↔ `lastPrefixChangeReason`）。
    reason_override: Option<String>,
}

impl CacheDiagnostics {
    pub fn new() -> Self {
        Self::default()
    }

    /// 请求前置记录：分段指纹、是否与上一轮相同、距上次请求的空闲（↔ `noteRequestStart`）。
    ///
    /// 判定顺序不能动：先算快照与键，再读基线，最后才写基线 —— 写之前读到的才是
    /// 「上一轮」。整段拼接的 key 仍然决定 `samePrefix`（历史口径），分段 diff 只
    /// 决定「变了哪几段」，两者刻意不合并：system 全是字符串时两者同步，但
    /// `["a","b"]` 与 `["a\nb"]` 拼出来的 key 相同而逐段哈希不同，这时 Node 报
    /// `samePrefix=true` 且不给段名。
    pub fn note_request_start(&mut self, input: &RequestInput<'_>) -> RequestPrefix {
        let texts = system_texts(input.messages);
        let snapshot = build_snapshot(&texts, input.tools, input.meta);
        let key = build_request_key(&snapshot, &texts);
        let map_key = baseline_key(input.session_id, input.provider_id);

        // 先把比较结果全部落地，再释放对基线的借用（写基线要 &mut self）。
        let (same_prefix, had_previous, idle_ms, diff, changed_segments) = {
            match self
                .baseline
                .iter()
                .find(|(existing, _)| existing == &map_key)
                .map(|(_, entry)| entry)
            {
                Some(previous) => {
                    let diff = diff_prefix(Some(&previous.snapshot), &snapshot);
                    let same_prefix = previous.key == key;
                    // 段名只在「键真的变了」时给：键没变就说明前缀没变，
                    // 这时 diff 看到的差异（例如换行折叠）不该进 reason。
                    let changed_segments = if same_prefix {
                        Vec::new()
                    } else {
                        prefix_change_segments(&diff)
                    };
                    (
                        same_prefix,
                        true,
                        input.now_ms - previous.at,
                        diff,
                        changed_segments,
                    )
                }
                None => (false, false, 0.0, diff_prefix(None, &snapshot), Vec::new()),
            }
        };

        self.remember(
            map_key,
            BaselineEntry {
                key: key.clone(),
                at: input.now_ms,
                snapshot: snapshot.clone(),
            },
        );
        self.current = Some(CurrentRequest {
            session_id: input.session_id.to_owned(),
            provider_id: input.provider_id.to_owned(),
            key: key.clone(),
            same_prefix,
            had_previous,
            idle_ms,
            changed_segments: changed_segments.clone(),
        });
        RequestPrefix {
            key,
            same_prefix,
            had_previous,
            idle_ms,
            changed_segments,
            diff,
            snapshot,
            meta: input.meta.to_vec(),
        }
    }

    /// hook 改写之后把基线换成真正发出去的字节（↔ `rebaseRequestMeta`）。
    ///
    /// 不这么做的话，被插件改写的 tools / messages 在诊断里不可见：既漏报「插件改了
    /// 工具」造成的失效，也会让下一次比较一直对着错误基线。返回 `false` 表示内容没变，
    /// 基线未动；`true` 表示基线已换成改写后的字节。
    pub fn rebase_request_meta(
        &mut self,
        input: &RequestInput<'_>,
        before: &PrefixSnapshot,
    ) -> bool {
        let texts = system_texts(input.messages);
        let mut after = build_snapshot(&texts, input.tools, &[]);
        // 计划元信息不属于内容前缀：Node 直接沿用改写前的 meta，这里照抄。
        after.meta = before.meta.clone();
        // `changed` 只看 tools 指纹与 system 逐条哈希；条数变化在 `system` 不等里已经体现。
        if before.tools == after.tools && before.system == after.system {
            return false;
        }
        let key = build_request_key(&after, &texts);
        self.remember(
            baseline_key(input.session_id, input.provider_id),
            BaselineEntry {
                key: key.clone(),
                at: input.now_ms,
                snapshot: after,
            },
        );
        // Node 只改当前请求的 key 与段名，`samePrefix` 保持请求开始时的判定 ——
        // 于是插件改写本身不会把这一笔判成 `prefix_changed`；只有当请求开始时前缀
        // 本来就变了，`plugin_rewrite` 才会跟着那次变化一起进 reason。
        if let Some(current) = self.current.as_mut() {
            current.key = key;
            current.changed_segments = vec![PLUGIN_REWRITE_SEGMENT.to_owned()];
        }
        true
    }

    /// 把一次 `usage` 折算成 `cacheState` / `cacheReason`（↔ `recordUsage` 的诊断块）。
    ///
    /// 三道门与 Node 一致：必须存在当前请求、会话与 provider 都要对上（后台会话的请求
    /// 不能拿去给前台会话算诊断）、`inputTokens` 必须有值（没有分母就没有判定意义）。
    /// 返回 `None` = 这一笔不上报诊断（事件里两个字段都不出现）。
    pub fn report_usage(&mut self, report: &UsageReport<'_>) -> Option<CacheReport> {
        let request = self.current.as_ref()?;
        if request.session_id != report.session_id || request.provider_id != report.provider_id {
            return None;
        }
        let input_tokens = report.input_tokens?;

        let prefix_changed = request.had_previous && !request.same_prefix;
        let observation = CacheObservation {
            protocol: report.protocol,
            cache_ttl: report.cache_ttl,
            cache_read_tokens: report.cache_read_tokens,
            cache_write_tokens: report.cache_write_tokens,
            input_tokens: Some(input_tokens),
            prefix_changed,
            // 空段名列表在 Node 里等于「不传」：`length` 为 0 时展开为空对象。
            changed_segments: if request.changed_segments.is_empty() {
                None
            } else {
                Some(request.changed_segments.clone())
            },
            had_same_prefix_before: request.same_prefix,
            idle_ms: request.idle_ms,
        };
        // 最小可缓存长度按模型分档：固定 2048 在低档模型上漏报、在高档模型上虚警。
        let verdict: CacheVerdict = classify_cache(
            &observation,
            CacheOptions {
                min_cacheable_tokens: Some(resolve_min_cacheable_tokens(
                    report.protocol,
                    report.model,
                )),
            },
        );

        let mut reason = None;
        if prefix_changed {
            // 工具目录自己知道「为什么变了」（tools_added / 边界重建原因）时优先用它，
            // 且只消费一次：这一笔用完就清空。
            reason = self
                .reason_override
                .take()
                .or_else(|| verdict.reason.clone());
        }
        // 状态没变就不重复给 reason（↔ `emittedCacheStates` 的比较）。
        let state_key = baseline_key(report.session_id, report.provider_id);
        if self.emitted.get(&state_key) != Some(&verdict.state) {
            self.emitted.insert(state_key, verdict.state);
            if reason.is_none() {
                reason = verdict.reason.clone();
            }
        }
        Some(CacheReport {
            state: verdict.state,
            reason,
        })
    }

    /// 切换 / 新建会话（↔ `useSession` / `newSession` 里的复位）。
    ///
    /// 当前请求与已上报状态作废，但**基线按会话分开存、不能清**：清了会让切回来的
    /// 第一笔请求又误报 `prefix_changed`，而用户恰恰是在切会话时看命中率。
    pub fn switch_session(&mut self) {
        self.current = None;
        self.emitted.clear();
        self.reason_override = None;
    }

    /// 记下「下一次前缀变化的原因」（↔ 写 `lastPrefixChangeReason` 的两处调用）。
    ///
    /// 工具目录追加（`tools_added`）与边界重建这类成因只有调用方知道；写成覆盖值，
    /// 等下一次 `prefix_changed` 时被 `report_usage` 消费。
    pub fn set_reason_override(&mut self, reason: impl Into<String>) {
        self.reason_override = Some(reason.into());
    }

    /// 当前基线条数（诊断与契约用，上限 [`PREFIX_META_LIMIT`]）。
    pub fn baseline_len(&self) -> usize {
        self.baseline.len()
    }

    /// 写入基线：删旧键再追加（写入即最近使用），超限从最旧开始淘汰。
    fn remember(&mut self, map_key: String, entry: BaselineEntry) {
        self.baseline.retain(|(existing, _)| existing != &map_key);
        self.baseline.push((map_key, entry));
        while self.baseline.len() > PREFIX_META_LIMIT {
            self.baseline.remove(0);
        }
    }
}

/// 一次 `usage` 报告里诊断需要的字段。
///
/// `protocol` / `cache_ttl` / `model` 由调用方从 `meow-providers::cache_plan` 的解析
/// 结果里取（`plan.protocol` / `plan.enabled ? plan.ttl : 无`）：TTL 要用解析后的实际
/// 档位，而不是用户配置原文。
#[derive(Debug, Clone)]
pub struct UsageReport<'a> {
    pub session_id: &'a str,
    pub provider_id: &'a str,
    pub protocol: ApiFormat,
    pub model: &'a str,
    pub cache_ttl: Option<CacheTtl>,
    /// `None` = 服务商未报告，与明确的 0 区分。
    pub cache_read_tokens: Option<f64>,
    pub cache_write_tokens: Option<f64>,
    pub input_tokens: Option<f64>,
}

/// 诊断结论（↔ usage 事件里的 `cacheState` / `cacheReason`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheReport {
    pub state: CacheState,
    pub reason: Option<String>,
}

impl CacheReport {
    /// usage 事件里那两个字段的形状：`cacheReason` 缺省不出现（不是 `null`）。
    pub fn to_value(&self) -> Value {
        let mut entries = vec![(
            "cacheState",
            Value::String(cache_state_str(self.state).to_owned()),
        )];
        if let Some(reason) = &self.reason {
            entries.push(("cacheReason", Value::String(reason.clone())));
        }
        js::object(entries)
    }
}

/// `CacheState` 的线上值（`meow-context` 的枚举只实现了 `Deserialize` + `Serialize`，
/// 这里按 `#[serde(rename)]` 的同一份字面量给一份 —— 不改别的 crate 是本批的约束）。
fn cache_state_str(state: CacheState) -> &'static str {
    match state {
        CacheState::Warm => "warm",
        CacheState::Cold => "cold",
        CacheState::Evicted => "evicted",
        CacheState::Unsupported => "unsupported",
        CacheState::Unknown => "unknown",
    }
}
