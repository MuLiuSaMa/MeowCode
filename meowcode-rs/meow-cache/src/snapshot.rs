//! 一次请求的分段前缀指纹（↔ `runtime.ts` 的 `noteRequestStart` / `rebaseRequestMeta`）。
//!
//! 这里只做「请求 → 快照」的拼装：system 段怎么切、工具表怎么取指纹、请求键怎么拼。
//! 指纹算法与 diff 本身在 `meow_context::prefix`（已经逐字节对齐 Node），本模块不复制。
//! 之所以要在这里再拼一次，是因为 Node 侧的拼接口径只存在于 `runtime.ts` 的内联代码里：
//! `systemTexts.join("\n")` 的哈希只能从**原文**算，快照里只剩逐段哈希，事后无法还原。

use std::collections::BTreeMap;

use meow_context::js;
use meow_context::prefix::{
    PrefixDiff, PrefixSnapshot, fingerprint_tools, prefix_hash, prefix_request_key,
};
use serde_json::Value;

/// 一次请求里诊断用得上的那部分入参。
///
/// `now_ms` 由调用方给（↔ `Date.now()`）：把墙钟抽出去，空闲时长才能被契约钉住。
#[derive(Debug, Clone)]
pub struct RequestInput<'a> {
    pub session_id: &'a str,
    pub provider_id: &'a str,
    pub now_ms: f64,
    pub messages: &'a [Value],
    pub tools: &'a [Value],
    /// 缓存计划的元信息（profile / ttl / breakpoints / sessionKey），顺序即序列化顺序。
    /// 由调用方从 `meow-providers::cache_plan` 的结果里取，本 crate 不重新解析 provider。
    pub meta: &'a [(String, String)],
}

/// system 段文本（↔ `noteRequestStart` 的收集循环）。
///
/// 只收 `role === "system"` 且 content **真值**的字符串：Node 的条件是
/// `message.role !== "system" || !message.content` 就跳过 —— 一条空串 system 消息不会
/// 多出一个前缀段。非字符串 content 在 Node 里会把数组喂给 `hash.update` 直接抛错，
/// 这里按「没有」处理（畸形输入不进契约）。
pub fn system_texts(messages: &[Value]) -> Vec<String> {
    let mut texts = Vec::new();
    for message in messages {
        if message.get("role").and_then(Value::as_str) != Some("system") {
            continue;
        }
        let Some(content) = message.get("content").and_then(Value::as_str) else {
            continue;
        };
        if content.is_empty() {
            continue;
        }
        texts.push(content.to_owned());
    }
    texts
}

/// 工具名列表（↔ `tools.map(tool => tool.function.name)`）。
pub fn tool_names(tools: &[Value]) -> Vec<String> {
    tools
        .iter()
        .map(|tool| {
            tool.get("function")
                .and_then(|function| function.get("name"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned()
        })
        .collect()
}

/// 逐工具指纹（↔ `tools.map(tool => hash(JSON.stringify(tool.function)))`）。
///
/// 入参是 `JSON.parse` 后的对象，`preserve_order` 保证键序与 Node 一致，所以这里能
/// 直接按 `JSON.stringify` 的口径重新序列化再取 16 位哈希。
pub fn tool_hashes(tools: &[Value]) -> Vec<String> {
    tools
        .iter()
        .map(|tool| {
            let function = tool.get("function").cloned().unwrap_or(Value::Null);
            prefix_hash(&js::stringify(&function))
        })
        .collect()
}

/// 从「system 原文 + 工具表 + 计划元信息」造分段快照（↔ `noteRequestStart` 的对象字面量）。
pub fn build_snapshot(
    texts: &[String],
    tools: &[Value],
    meta: &[(String, String)],
) -> PrefixSnapshot {
    PrefixSnapshot {
        tools: fingerprint_tools(tools),
        system: texts.iter().map(|text| prefix_hash(text)).collect(),
        tool_names: Some(tool_names(tools)),
        tool_hashes: Some(tool_hashes(tools)),
        // BTreeMap 只服务 `diff_prefix` 的 metaChanged（它自己会按 UTF-16 重排），
        // 序列化用的插入序留在 `RequestPrefix::meta` 里。
        meta: Some(meta.iter().cloned().collect::<BTreeMap<_, _>>()),
    }
}

/// 请求前缀键（↔ `${toolsFingerprint}|${hash(systemTexts.join("\n"))}`）。
///
/// `samePrefix` 的判定口径就是它：必须用**原文**拼，不能用逐段哈希再拼。
pub fn build_request_key(snapshot: &PrefixSnapshot, texts: &[String]) -> String {
    prefix_request_key(&snapshot.tools, texts)
}

/// 一次请求的前缀诊断结果（↔ `runtime.ts` 的 `currentRequest` 加该次快照与 diff）。
#[derive(Debug, Clone)]
pub struct RequestPrefix {
    pub key: String,
    pub same_prefix: bool,
    pub had_previous: bool,
    pub idle_ms: f64,
    pub changed_segments: Vec<String>,
    pub diff: PrefixDiff,
    pub snapshot: PrefixSnapshot,
    /// 计划元信息的**插入序**（仅供序列化；比较走 `snapshot.meta`）。
    ///
    /// 为什么留两份：`PrefixSnapshot.meta` 是 BTreeMap（`diff_prefix` 要按 key 查），
    /// 而 runtime 的快照字面量里 meta 是 `profile → ttl → breakpoints → sessionKey`；
    /// 契约要连这个顺序一起锁。
    pub meta: Vec<(String, String)>,
}

impl RequestPrefix {
    /// 诊断视图（契约回放与日志共用）：键序对齐 `noteRequestStart` 的快照字面量与
    /// 本结构自己的字段顺序，`changedSegments` 为空时仍然是 `[]`（Node 里它就是数组）。
    pub fn to_value(&self) -> Value {
        let mut snapshot = vec![
            ("tools", Value::String(self.snapshot.tools.clone())),
            ("system", string_array(&self.snapshot.system)),
        ];
        if let Some(names) = &self.snapshot.tool_names {
            snapshot.push(("toolNames", string_array(names)));
        }
        if let Some(hashes) = &self.snapshot.tool_hashes {
            snapshot.push(("toolHashes", string_array(hashes)));
        }
        snapshot.push((
            "meta",
            js::object(
                self.meta
                    .iter()
                    .map(|(key, value)| (key.as_str(), Value::String(value.clone())))
                    .collect(),
            ),
        ));
        js::object(vec![
            ("key", Value::String(self.key.clone())),
            ("samePrefix", Value::Bool(self.same_prefix)),
            ("hadPrevious", Value::Bool(self.had_previous)),
            ("idleMs", js::number_value(self.idle_ms)),
            ("changedSegments", string_array(&self.changed_segments)),
            ("diff", self.diff.to_value()),
            ("snapshot", js::object(snapshot)),
        ])
    }
}

fn string_array(items: &[String]) -> Value {
    Value::Array(items.iter().cloned().map(Value::String).collect())
}
