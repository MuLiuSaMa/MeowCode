//! 前缀分段快照与 diff（↔ `src/agent/cache-diagnostics.ts` 的 `PrefixSnapshot` / `PrefixDiff` /
//! `diffPrefix` / `prefixChangeSegments`）。
//!
//! 把 tools 与 system 拼成一个 sha1 只能回答「变了」，回答不了「谁变了」——
//! 一次 MCP 工具上线、一次 AGENTS.md 重载、一次语色切换在诊断上长得一模一样。
//! 分段比较把三者拆开（对照 cc-haha 的 `promptCacheBreakDetection`：
//! system / 每个工具 / betas 各自哈希）。
//!
//! 指纹的**计算**也在本模块：[`sha1_hex`] / [`prefix_hash`] / [`fingerprint_tools`] /
//! [`prefix_request_key`] 对齐 `runtime.ts` 的 `noteRequestStart` 与 `tool-catalog.ts`
//! 的 `fingerprintTools`；比较与段名生成才是 `classifyCache` 的 `changedSegments` 来源。

use std::cmp::Ordering;
use std::collections::BTreeMap;

use serde_json::Value;

use crate::js;

/// SHA-1 摘要（小写十六进制，40 位）。↔ `createHash("sha1").update(text).digest("hex")`。
///
/// 工作区没有 sha1 依赖，这里按 FIPS 180-4 自带一份实现：前缀指纹只是诊断用的
/// 内容哈希，不值得为它拉一个 crate（也会把整棵依赖树拖进 `meow-context`）。
/// 入参按 UTF-8 字节哈希 —— 与 Node 的 `hash.update(string)` 一致。
pub fn sha1_hex(text: &str) -> String {
    let mut state: [u32; 5] = [
        0x6745_2301,
        0xefcd_ab89,
        0x98ba_dcfe,
        0x1032_5476,
        0xc3d2_e1f0,
    ];
    let bytes = text.as_bytes();
    let bit_length = (bytes.len() as u64).wrapping_mul(8);

    let mut padded = Vec::with_capacity(bytes.len() + 72);
    padded.extend_from_slice(bytes);
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_length.to_be_bytes());

    let mut schedule = [0u32; 80];
    for chunk in padded.chunks_exact(64) {
        for (index, word) in schedule.iter_mut().take(16).enumerate() {
            let offset = index * 4;
            *word = u32::from_be_bytes([
                chunk[offset],
                chunk[offset + 1],
                chunk[offset + 2],
                chunk[offset + 3],
            ]);
        }
        for index in 16..80 {
            schedule[index] = (schedule[index - 3]
                ^ schedule[index - 8]
                ^ schedule[index - 14]
                ^ schedule[index - 16])
                .rotate_left(1);
        }

        let mut a = state[0];
        let mut b = state[1];
        let mut c = state[2];
        let mut d = state[3];
        let mut e = state[4];
        for (index, word) in schedule.iter().enumerate() {
            let (function, constant) = match index {
                0..=19 => ((b & c) | (!b & d), 0x5a82_7999u32),
                20..=39 => (b ^ c ^ d, 0x6ed9_eba1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8f1b_bcdc),
                _ => (b ^ c ^ d, 0xca62_c1d6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(function)
                .wrapping_add(e)
                .wrapping_add(constant)
                .wrapping_add(*word);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        state[0] = state[0].wrapping_add(a);
        state[1] = state[1].wrapping_add(b);
        state[2] = state[2].wrapping_add(c);
        state[3] = state[3].wrapping_add(d);
        state[4] = state[4].wrapping_add(e);
    }

    let mut hex = String::with_capacity(40);
    for word in state {
        hex.push_str(&format!("{word:08x}"));
    }
    hex
}

/// 前缀指纹：sha1 截前 16 位（↔ `runtime.ts` 的 `hash`，system 段与逐工具段都用它）。
pub fn prefix_hash(text: &str) -> String {
    sha1_hex(text).chars().take(16).collect()
}

/// 工具定义的字节键（↔ `tool-catalog.ts` 的 `definitionKey`）：
/// 只取 `description` 与 `parameters`，缺省的键在 `JSON.stringify` 里本就不出现。
fn tool_definition_key(tool: &Value) -> String {
    let function = tool.get("function").unwrap_or(&Value::Null);
    let mut entries: Vec<(&str, Value)> = Vec::new();
    for key in ["description", "parameters"] {
        if let Some(value) = function.get(key) {
            entries.push((key, value.clone()));
        }
    }
    js::stringify(&js::object(entries))
}

/// 工具块字节指纹（↔ `fingerprintTools`）：`name \0 {description, parameters} \0`
/// 逐工具拼进 sha1，返回完整 40 位十六进制。
pub fn fingerprint_tools(tools: &[Value]) -> String {
    let mut payload = String::new();
    for tool in tools {
        let name = tool
            .get("function")
            .and_then(|function| function.get("name"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        payload.push_str(name);
        payload.push('\0');
        payload.push_str(&tool_definition_key(tool));
        payload.push('\0');
    }
    sha1_hex(&payload)
}

/// 请求前缀键（↔ `runtime.ts` 的 `${toolsFingerprint}|${hash(systemTexts.join("\n"))}`）。
///
/// `samePrefix` 的判定口径就是它：整段拼接的键必须与历史一致，所以这里保留
/// 「工具指纹 | system 全文指纹」的拼法，不换成分段结构。
pub fn prefix_request_key(tools_fingerprint: &str, system_texts: &[String]) -> String {
    format!(
        "{tools_fingerprint}|{}",
        prefix_hash(&system_texts.join("\n"))
    )
}

/// 工具 + system 的分段前缀指纹。
///
/// `tool_hashes` / `tool_names` 是可选的逐工具视图：只给整体 tools 指纹时，
/// 掉了缓存只能报「工具段变了」；带上逐工具指纹才能说出「第几个、哪个工具变了」。
/// `meta` 记缓存计划（画像 / TTL / 断点 / 会话键），只用于排除配置漂移，
/// **不参与**「内容前缀是否变化」的判定。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PrefixSnapshot {
    pub tools: String,
    pub system: Vec<String>,
    pub tool_hashes: Option<Vec<String>>,
    pub tool_names: Option<Vec<String>>,
    pub meta: Option<BTreeMap<String, String>>,
}

impl PrefixSnapshot {
    /// 从 JSON 形状构造。
    ///
    /// Node 的入参是 TS 类型而非运行时校验：缺 `system` 会在 `.length` 上抛错，
    /// 非字符串元素会原样参与 `!==` 比较。Rust 侧按「缺省 = 空数组 / 非字符串 = 空串」
    /// 收口，畸形输入不进契约。
    pub fn from_value(value: &Value) -> Self {
        let string_list = |key: &str| -> Option<Vec<String>> {
            value.get(key).and_then(Value::as_array).map(|items| {
                items
                    .iter()
                    .map(|item| item.as_str().unwrap_or_default().to_owned())
                    .collect()
            })
        };
        let meta = value.get("meta").and_then(Value::as_object).map(|map| {
            map.iter()
                .map(|(key, item)| (key.clone(), item.as_str().unwrap_or_default().to_owned()))
                .collect()
        });
        Self {
            tools: value
                .get("tools")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            system: string_list("system").unwrap_or_default(),
            tool_hashes: string_list("toolHashes"),
            tool_names: string_list("toolNames"),
            meta,
        }
    }

    /// 按 `runtime.ts` 构造快照的键序序列化；缺省字段不出现（不是 `null`）。
    pub fn to_value(&self) -> Value {
        let mut entries = vec![
            ("tools", Value::String(self.tools.clone())),
            (
                "system",
                Value::Array(self.system.iter().cloned().map(Value::String).collect()),
            ),
        ];
        if let Some(names) = &self.tool_names {
            entries.push((
                "toolNames",
                Value::Array(names.iter().cloned().map(Value::String).collect()),
            ));
        }
        if let Some(hashes) = &self.tool_hashes {
            entries.push((
                "toolHashes",
                Value::Array(hashes.iter().cloned().map(Value::String).collect()),
            ));
        }
        if let Some(meta) = &self.meta {
            entries.push((
                "meta",
                Value::Object(
                    meta.iter()
                        .map(|(key, item)| (key.clone(), Value::String(item.clone())))
                        .collect(),
                ),
            ));
        }
        js::object(entries)
    }
}

/// 一次逐工具改写：`index` 是工具在下标中的位置，`name` 取自新快照的 `toolNames`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolChange {
    pub index: usize,
    pub name: String,
}

/// `diffPrefix` 的返回。`toolChanges` / `metaChanged` 为空即不出现（不是 `[]`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrefixDiff {
    pub changed: bool,
    pub tools: bool,
    /// 内容变化的 system 下标（只在两次条数一致时逐条比对）。
    pub system: Vec<usize>,
    /// system 条数变了：下标对齐不可信，只能整体归因。
    pub count_changed: bool,
    /// 逐工具改写（只在两次快照都带 toolHashes 时给出；追加 / 删除不在此列）。
    pub tool_changes: Option<Vec<ToolChange>>,
    /// 计划元信息变化项（profile / ttl / breakpoints / sessionKey）；不算内容前缀变化。
    pub meta_changed: Option<Vec<String>>,
}

impl PrefixDiff {
    /// 按 Node 返回字面量的键序序列化。
    pub fn to_value(&self) -> Value {
        let mut entries = vec![
            ("changed", Value::Bool(self.changed)),
            ("tools", Value::Bool(self.tools)),
            (
                "system",
                Value::Array(
                    self.system
                        .iter()
                        .map(|index| js::number_value(*index as f64))
                        .collect(),
                ),
            ),
            ("countChanged", Value::Bool(self.count_changed)),
        ];
        if let Some(changes) = &self.tool_changes {
            if !changes.is_empty() {
                entries.push((
                    "toolChanges",
                    Value::Array(
                        changes
                            .iter()
                            .map(|change| {
                                js::object(vec![
                                    ("index", js::number_value(change.index as f64)),
                                    ("name", Value::String(change.name.clone())),
                                ])
                            })
                            .collect(),
                    ),
                ));
            }
        }
        if let Some(changed) = &self.meta_changed {
            if !changed.is_empty() {
                entries.push((
                    "metaChanged",
                    Value::Array(changed.iter().cloned().map(Value::String).collect()),
                ));
            }
        }
        js::object(entries)
    }
}

impl PrefixDiff {
    /// 从 JSON 形状构造（契约回放与调用方诊断共用）。
    pub fn from_value(value: &Value) -> Self {
        let flag = |key: &str| value.get(key).and_then(Value::as_bool).unwrap_or(false);
        let list = |key: &str| value.get(key).and_then(Value::as_array);
        let system = list("system")
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.as_u64())
                    .map(|index| index as usize)
                    .collect()
            })
            .unwrap_or_default();
        let tool_changes = list("toolChanges").map(|items| {
            items
                .iter()
                .map(|item| ToolChange {
                    index: item.get("index").and_then(Value::as_u64).unwrap_or(0) as usize,
                    name: item
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                })
                .collect::<Vec<_>>()
        });
        let meta_changed = list("metaChanged").map(|items| {
            items
                .iter()
                .map(|item| item.as_str().unwrap_or_default().to_owned())
                .collect::<Vec<_>>()
        });
        Self {
            changed: flag("changed"),
            tools: flag("tools"),
            system,
            count_changed: flag("countChanged"),
            tool_changes: tool_changes.filter(|changes| !changes.is_empty()),
            meta_changed: meta_changed.filter(|changes| !changes.is_empty()),
        }
    }
}

fn diff_tools(previous: &PrefixSnapshot, next: &PrefixSnapshot) -> Vec<ToolChange> {
    let (Some(previous_hashes), Some(next_hashes)) = (&previous.tool_hashes, &next.tool_hashes)
    else {
        return Vec::new();
    };
    let mut changes = Vec::new();
    let shared = previous_hashes.len().min(next_hashes.len());
    for index in 0..shared {
        if previous_hashes[index] == next_hashes[index] {
            continue;
        }
        let name = next
            .tool_names
            .as_ref()
            .and_then(|names| names.get(index))
            .cloned()
            .unwrap_or_else(|| format!("#{index}"));
        changes.push(ToolChange { index, name });
    }
    changes
}

/// `Array.prototype.sort()` 的字符串比较：按 UTF-16 码元序，不是 Unicode 标量序。
fn utf16_cmp(a: &str, b: &str) -> Ordering {
    a.encode_utf16().cmp(b.encode_utf16())
}

fn diff_meta(
    previous: Option<&BTreeMap<String, String>>,
    next: Option<&BTreeMap<String, String>>,
) -> Vec<String> {
    let (Some(previous), Some(next)) = (previous, next) else {
        return Vec::new();
    };
    let mut keys: Vec<&String> = previous.keys().chain(next.keys()).collect();
    keys.sort_by(|a, b| utf16_cmp(a, b));
    keys.dedup();
    keys.into_iter()
        .filter(|key| previous.get(*key) != next.get(*key))
        .cloned()
        .collect()
}

/// 比较两次请求的前缀分段指纹（↔ `diffPrefix`）。
pub fn diff_prefix(previous: Option<&PrefixSnapshot>, next: &PrefixSnapshot) -> PrefixDiff {
    let Some(previous) = previous else {
        return PrefixDiff {
            changed: false,
            tools: false,
            system: Vec::new(),
            count_changed: false,
            tool_changes: None,
            meta_changed: None,
        };
    };
    let tools = previous.tools != next.tools;
    let count_changed = previous.system.len() != next.system.len();
    let mut system = Vec::new();
    let shared = previous.system.len().min(next.system.len());
    for index in 0..shared {
        if previous.system[index] != next.system[index] {
            system.push(index);
        }
    }
    let tool_changes = diff_tools(previous, next);
    let meta_changed = diff_meta(previous.meta.as_ref(), next.meta.as_ref());
    PrefixDiff {
        changed: tools || count_changed || !system.is_empty(),
        tools,
        system,
        count_changed,
        tool_changes: (!tool_changes.is_empty()).then_some(tool_changes),
        meta_changed: (!meta_changed.is_empty()).then_some(meta_changed),
    }
}

/// 差异 → 可读段名（↔ `prefixChangeSegments`）。段名进 `cacheReason`，
/// UI 的 rebuilds 计数按 reason 分桶，于是「到底是谁在炸前缀」可以直接按段统计出来。
///
/// 逐工具改写优先报 `tools[名字]`：MCP 热更新时能直接定位到是哪个工具的描述 / 参数
/// 变了；只有整体指纹或数量变化（追加 / 删除）时才退回 `tools`。
pub fn prefix_change_segments(diff: &PrefixDiff) -> Vec<String> {
    let mut segments = Vec::new();
    if diff
        .tool_changes
        .as_ref()
        .is_some_and(|changes| !changes.is_empty())
    {
        for change in diff.tool_changes.as_ref().unwrap_or(&Vec::new()) {
            segments.push(format!("tools[{}]", change.name));
        }
    } else if diff.tools {
        segments.push("tools".to_owned());
    }
    if diff.count_changed {
        segments.push("system_count".to_owned());
    }
    for index in &diff.system {
        segments.push(format!("system[{index}]"));
    }
    segments
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn snapshot(value: Value) -> PrefixSnapshot {
        PrefixSnapshot::from_value(&value)
    }

    #[test]
    fn sha1_matches_the_fips_180_4_vectors() {
        assert_eq!(sha1_hex(""), "da39a3ee5e6b4b0d3255bfef95601890afd80709");
        assert_eq!(sha1_hex("abc"), "a9993e364706816aba3e25717850c26c9cd0d89d");
        assert_eq!(
            sha1_hex(&"a".repeat(1_000_000)),
            "34aa973cd4c4daa4f61eeb2bdbad27316534016f"
        );
        // 47 字节：落在「一个分组放不下填充」的边界上（uint64 长度域要另起一块）。
        assert_eq!(
            sha1_hex("abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "84983e441c3bd26ebaae4aa1f95129e5e54670f1"
        );
        // 55 / 56 / 64 字节：填充长度跨分组的三个拐点。
        assert_eq!(sha1_hex(&"x".repeat(55)).len(), 40);
        assert_eq!(sha1_hex(&"x".repeat(56)).len(), 40);
        assert_eq!(sha1_hex(&"x".repeat(64)).len(), 40);
    }

    #[test]
    fn prefix_hash_truncates_to_sixteen_hex_digits() {
        let hash = prefix_hash("stable prefix");
        assert_eq!(hash.len(), 16);
        assert!(sha1_hex("stable prefix").starts_with(&hash));
    }

    #[test]
    fn empty_tool_list_fingerprints_the_empty_payload() {
        assert_eq!(fingerprint_tools(&[]), sha1_hex(""));
    }

    #[test]
    fn no_previous_snapshot_is_not_a_change() {
        let diff = diff_prefix(None, &snapshot(json!({"tools":"t1","system":["a"]})));
        assert_eq!(
            diff.to_value(),
            json!({"changed":false,"tools":false,"system":[],"countChanged":false})
        );
    }

    #[test]
    fn identical_snapshots_are_unchanged() {
        let previous = snapshot(json!({"tools":"t1","system":["a","b"]}));
        let next = snapshot(json!({"tools":"t1","system":["a","b"]}));
        assert!(!diff_prefix(Some(&previous), &next).changed);
    }

    #[test]
    fn tool_and_system_changes_are_attributed_separately() {
        let previous = snapshot(json!({
            "tools":"t1",
            "system":["a","b","c"],
            "toolHashes":["h1","h2"],
            "toolNames":["read_file","edit_file"]
        }));
        let next = snapshot(json!({
            "tools":"t1",
            "system":["a","B","c"],
            "toolHashes":["h1","h3"],
            "toolNames":["read_file","edit_file"]
        }));
        let diff = diff_prefix(Some(&previous), &next);
        assert_eq!(diff.system, vec![1]);
        assert_eq!(
            prefix_change_segments(&diff),
            vec!["tools[edit_file]", "system[1]"]
        );
    }

    #[test]
    fn appended_system_message_reports_the_count() {
        let previous = snapshot(json!({"tools":"t1","system":["a","b"]}));
        let next = snapshot(json!({"tools":"t1","system":["a","b","style"]}));
        let diff = diff_prefix(Some(&previous), &next);
        assert!(diff.count_changed);
        assert_eq!(prefix_change_segments(&diff), vec!["system_count"]);
    }
}
