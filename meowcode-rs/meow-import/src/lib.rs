//! 从其它 AI 客户端导入配置：来源探测、导入计划与落盘。
//!
//! 对应 `src/server/data-import.ts` 的 `detectImportSources` / `planImport` /
//! `applyImportItem` / `applyImport`。本模块负责探测与 plan（响应只回
//! `{ group, name, key? }`，正文是惰性的）；写盘在 [`apply`]，按 `key` 重新定位来源会话
//! 再解正文。
//!
//! 契约的三个大坑，都在这里按 Node 的口径钉死：
//!
//! 1. **键序**：`Object.entries()` 的顺序决定 plan 里条目的顺序。JS 对象的键序是
//!    「数组索引键按数值升序在前，其余按插入顺序在后」，JSON / TOML 的文档顺序只是
//!    后半段——见 [`js_entries`]。
//! 2. **`node:sqlite` 的类型**：INTEGER 超出 ±(2^53-1) 时 `node:sqlite` 直接抛
//!    `RangeError`（整条 `.all()` 作废），BLOB 回的是 `Uint8Array`，非字符串的
//!    `title` 会让 `title?.trim()` 抛 TypeError——见 [`sqlite`]。
//! 3. **zstd 多帧**：`zstdDecompressSync` 只解第一帧、忽略尾随数据——见 [`zstdframes`]。

use std::cmp::Ordering;
use std::collections::HashSet;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::{Map, Value};

use meow_store::js::{is_js_space, mtime_ms, trim_js};

/// 导入的写操作（`applyImportItem` / `applyImport`）。由 import 写路由那一刀填充。
pub mod apply;

// ---------------------------------------------------------------------------
// 公开类型
// ---------------------------------------------------------------------------

/// 八个来源，顺序就是 `/import/sources` 响应里的顺序。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppId {
    Qoder,
    QoderIntl,
    WorkBuddy,
    WorkBuddyAi,
    Zcode,
    OpenCode,
    Dsh,
    Codex,
}

impl AppId {
    pub const ALL: [AppId; 8] = [
        AppId::Qoder,
        AppId::QoderIntl,
        AppId::WorkBuddy,
        AppId::WorkBuddyAi,
        AppId::Zcode,
        AppId::OpenCode,
        AppId::Dsh,
        AppId::Codex,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            AppId::Qoder => "qoder",
            AppId::QoderIntl => "qoderintl",
            AppId::WorkBuddy => "workbuddy",
            AppId::WorkBuddyAi => "workbuddyai",
            AppId::Zcode => "zcode",
            AppId::OpenCode => "opencode",
            AppId::Dsh => "dsh",
            AppId::Codex => "codex",
        }
    }

    /// 与 Node 的 `!==` 逐个比较等价：只认这八个字符串。
    pub fn parse(text: &str) -> Option<AppId> {
        AppId::ALL.into_iter().find(|app| app.as_str() == text)
    }

    fn workbuddy_root(self) -> &'static str {
        match self {
            AppId::WorkBuddy => ".workbuddy",
            _ => ".workbuddy-ai",
        }
    }

    fn workbuddy_label(self) -> &'static str {
        match self {
            AppId::WorkBuddy => "WorkBuddy",
            _ => "WorkBuddyAI",
        }
    }

    /// Qoder 系桌面端的会话库（`AppData/Roaming/<bundle>/main.sqlite`）。
    fn qoder_app_db(self) -> Option<PathBuf> {
        let bundle = match self {
            AppId::Qoder => "com.qodercn.app.stable",
            AppId::QoderIntl => "com.qoder.app.stable",
            _ => return None,
        };
        Some(
            Path::new("AppData")
                .join("Roaming")
                .join(bundle)
                .join("main.sqlite"),
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupId {
    Mcp,
    Memory,
    Skills,
    Tasks,
}

impl GroupId {
    pub const ALL: [GroupId; 4] = [
        GroupId::Mcp,
        GroupId::Memory,
        GroupId::Skills,
        GroupId::Tasks,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            GroupId::Mcp => "mcp",
            GroupId::Memory => "memory",
            GroupId::Skills => "skills",
            GroupId::Tasks => "tasks",
        }
    }

    pub fn parse(text: &str) -> Option<GroupId> {
        GroupId::ALL
            .into_iter()
            .find(|group| group.as_str() == text)
    }
}

/// `/import/sources` 响应里的一项：`{ appId, detected, groups: [{ id, count }] }`。
#[derive(Debug, Clone, Serialize)]
pub struct ImportSource {
    #[serde(rename = "appId")]
    pub app_id: &'static str,
    pub detected: bool,
    pub groups: Vec<ImportSourceGroup>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ImportSourceGroup {
    pub id: &'static str,
    pub count: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct ImportSourcesResponse {
    pub sources: Vec<ImportSource>,
}

/// plan 里的一条待导入项。字段顺序照 `ImportPlanItem` 的声明顺序；路由只取前三个。
#[derive(Debug, Clone, Serialize)]
pub struct ImportPlanItem {
    pub group: &'static str,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_path: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub index_line: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entry: Option<McpServerEntry>,
}

/// `/import/plan` 真正回出去的一项：`items.map(({group, name, key}) => ({group, name, ...(key ? {key} : {})}))`。
#[derive(Debug, Clone, Serialize)]
pub struct RoutePlanItem {
    pub group: &'static str,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ImportPlanResponse {
    pub items: Vec<RoutePlanItem>,
}

impl ImportPlanItem {
    /// `key` 是 falsy（`undefined` / `""`）时整键不出现。
    pub fn to_route(&self) -> RoutePlanItem {
        RoutePlanItem {
            group: self.group,
            name: self.name.clone(),
            key: self.key.clone().filter(|key| !key.is_empty()),
        }
    }
}

/// MCP 连接器条目。键序照 Node 的构造顺序：`{url}` / `{command, args?, env?}`。
///
/// `env` 是 `Value` 而不是对象：`mcpFromOpencodeConfig` 只判 `typeof === "object"`
/// （数组也算），所以 `environment: ["A=1"]` 会被原样带进 plan 与 `mcp.json`。
#[derive(Debug, Clone, Serialize)]
pub struct McpServerEntry {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub args: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub env: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

/// `planImport` 里唯一会往外抛的路径：`readMeowMcp()` 没有 `.catch()`，
/// `~/.meowcode/mcp.json` 存在但不是合法 JSON 时整条路由回 400 `invalid_request`。
#[derive(Debug, Clone)]
pub struct PlanError {
    pub message: String,
}

impl std::fmt::Display for PlanError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for PlanError {}

// ---------------------------------------------------------------------------
// 常量（照抄 data-import.ts）
// ---------------------------------------------------------------------------

const MEMORY_INDEX_NAME: &str = "MEMORY.md";
const WALK_MAX_DEPTH: usize = 6;
const MAX_TASK_SESSIONS_PER_APPLY: usize = 300;
const MAX_MESSAGE_CHARS: usize = 20_000;
/// `importedTaskKeys` 只读会话文件头这么多字节。
const SESSION_HEADER_BYTES: usize = 4096;
/// `peekWorkBuddyConversation` 读文件头这么多字节。
const PEEK_BYTES: usize = 64 * 1024;

/// `clipMessage`：超过 2 万个 UTF-16 码元就截断并补一行提示。
pub(crate) fn clip_message(text: &str) -> String {
    if js::utf16_len(text) > MAX_MESSAGE_CHARS {
        format!(
            "{}\n…（已截断）",
            js::slice(text, 0, Some(MAX_MESSAGE_CHARS as isize))
        )
    } else {
        text.to_owned()
    }
}

// ---------------------------------------------------------------------------
// JS 语义
// ---------------------------------------------------------------------------

mod js {
    use super::*;

    /// `Object.entries()` 的顺序：数组索引键（规范数值串，0..=2^32-2）按数值升序在前，
    /// 其余按插入顺序在后。serde_json / toml 的 `preserve_order` 只保证后半段。
    pub fn entries(value: &Value) -> Vec<(String, &Value)> {
        let pairs: Vec<(String, &Value)> = match value {
            Value::Object(map) => map.iter().map(|(key, item)| (key.clone(), item)).collect(),
            Value::Array(items) => items
                .iter()
                .enumerate()
                .map(|(index, item)| (index.to_string(), item))
                .collect(),
            _ => Vec::new(),
        };
        let mut indexed: Vec<(u32, (String, &Value))> = Vec::new();
        let mut named: Vec<(String, &Value)> = Vec::new();
        for pair in pairs {
            match array_index(&pair.0) {
                Some(index) => indexed.push((index, pair)),
                None => named.push(pair),
            }
        }
        indexed.sort_by_key(|(index, _)| *index);
        indexed
            .into_iter()
            .map(|(_, pair)| pair)
            .chain(named)
            .collect()
    }

    /// 规范数组索引：十进制、无前导零、`0..=4294967294`。
    pub fn array_index(key: &str) -> Option<u32> {
        if key.is_empty() || !key.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        if key.len() > 1 && key.starts_with('0') {
            return None;
        }
        let value: u64 = key.parse().ok()?;
        (value <= 4_294_967_294).then_some(value as u32)
    }

    /// `value[key]`：对象查键，数组按下标查（字符串键不是索引就是 `undefined`）。
    pub fn get<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
        match value {
            Value::Object(map) => map.get(key),
            Value::Array(items) => array_index(key).and_then(|index| items.get(index as usize)),
            _ => None,
        }
    }

    /// JS 真值：只有 `null` / `false` / `0` / `NaN` / `""` 是 falsy。
    pub fn truthy(value: Option<&Value>) -> bool {
        match value {
            None | Some(Value::Null) => false,
            Some(Value::Bool(flag)) => *flag,
            Some(Value::Number(number)) => number
                .as_f64()
                .is_some_and(|value| value != 0.0 && !value.is_nan()),
            Some(Value::String(text)) => !text.is_empty(),
            Some(Value::Array(_) | Value::Object(_)) => true,
        }
    }

    /// `Number.prototype.toString()` 的常用子集：整数走十进制，1e21 以上才用指数。
    pub fn number_to_string(value: f64) -> String {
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
        // Rust 的 `{}` 就是最短可往返的十进制，1e-7 <= |x| < 1e21 区间内与 JS 一致
        format!("{value}")
    }

    /// `text.split(/\r?\n/)`：按 `\n` 切，丢掉紧挨着它的那一个 `\r`。
    pub fn split_lines(text: &str) -> Vec<&str> {
        text.split('\n')
            .map(|piece| piece.strip_suffix('\r').unwrap_or(piece))
            .collect()
    }

    /// `String.prototype.slice`：按 UTF-16 码元算，负数从尾部数，越界截断。
    /// 切在代理对中间时 Node 会留下孤立代理，Rust 存不下——`from_utf16_lossy` 换成
    /// U+FFFD（`codexIdFromFileName` 的正则照样不匹配，结果一致）。
    pub fn slice(text: &str, start: isize, end: Option<isize>) -> String {
        let units: Vec<u16> = text.encode_utf16().collect();
        let len = units.len() as isize;
        let resolve = |index: isize| -> isize {
            let resolved = if index < 0 { len + index } else { index };
            resolved.clamp(0, len)
        };
        let from = resolve(start);
        let to = end.map(resolve).unwrap_or(len).max(from);
        String::from_utf16_lossy(&units[from as usize..to as usize])
    }

    pub fn utf16_len(text: &str) -> usize {
        text.encode_utf16().count()
    }

    /// `text.slice(0, n)` 是否落在代理对中间（Node 会留下孤立代理）。
    pub fn splits_surrogate_pair(text: &str, start: isize, end: Option<isize>) -> bool {
        let units: Vec<u16> = text.encode_utf16().collect();
        let len = units.len() as isize;
        let resolve = |index: isize| -> isize {
            let resolved = if index < 0 { len + index } else { index };
            resolved.clamp(0, len)
        };
        let from = resolve(start) as usize;
        let to = end.map(resolve).unwrap_or(len).max(from as isize) as usize;
        let is_low = |unit: u16| (0xDC00..=0xDFFF).contains(&unit);
        let is_high = |unit: u16| (0xD800..=0xDBFF).contains(&unit);
        (from < units.len() && is_low(units[from])) || (to < units.len() && is_high(units[to]))
    }

    /// `haystack.replace(needle, replacement)`：只替第一处，替换串里的 `$` 模式照
    /// `GetSubstitution` 处理（`$$` / `$&` / `` $` `` / `$'`；没有捕获组，`$1` 保持字面）。
    pub fn replace_first(haystack: &str, needle: &str, replacement: &str) -> String {
        let Some(at) = haystack.find(needle) else {
            return haystack.to_owned();
        };
        let mut out = String::with_capacity(haystack.len());
        out.push_str(&haystack[..at]);
        out.push_str(&substitute(replacement, haystack, at, needle));
        out.push_str(&haystack[at + needle.len()..]);
        out
    }

    fn substitute(replacement: &str, haystack: &str, at: usize, matched: &str) -> String {
        let mut out = String::with_capacity(replacement.len());
        let mut chars = replacement.char_indices().peekable();
        while let Some((index, c)) = chars.next() {
            if c != '$' {
                out.push(c);
                continue;
            }
            match chars.peek().map(|(_, next)| *next) {
                Some('$') => {
                    chars.next();
                    out.push('$');
                }
                Some('&') => {
                    chars.next();
                    out.push_str(matched);
                }
                Some('`') => {
                    chars.next();
                    out.push_str(&haystack[..at]);
                }
                Some('\'') => {
                    chars.next();
                    out.push_str(&haystack[at + matched.len()..]);
                }
                // `$n` / `$nn`：模式是字符串，没有捕获组 → 原样保留
                _ => out.push_str(&replacement[index..index + 1]),
            }
        }
        out
    }

    /// `text.replace(/\s+/g, " ")`。
    pub fn collapse_whitespace(text: &str) -> String {
        let mut out = String::with_capacity(text.len());
        let mut in_run = false;
        for c in text.chars() {
            if is_js_space(c) {
                if !in_run {
                    out.push(' ');
                    in_run = true;
                }
            } else {
                out.push(c);
                in_run = false;
            }
        }
        out
    }

    /// `/^<[a-z_]/`：注入的上下文包裹一律以小写标签开头。
    pub fn starts_with_tag(text: &str) -> bool {
        let mut chars = text.chars();
        chars.next() == Some('<')
            && chars
                .next()
                .is_some_and(|c| c.is_ascii_lowercase() || c == '_')
    }

    /// `/^[0-9a-f-]{36}$/i`。
    pub fn is_uuid_like(text: &str) -> bool {
        text.len() == 36
            && text
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() || byte == b'-')
    }

    /// `text.replace(/^prefix/, "")`。
    pub fn strip_prefix_once(text: &str, prefix: &str) -> String {
        text.strip_prefix(prefix).unwrap_or(text).to_owned()
    }

    /// `text.replace(/suffix$/, "")`。
    pub fn strip_suffix_once(text: &str, suffix: &str) -> String {
        text.strip_suffix(suffix).unwrap_or(text).to_owned()
    }

    /// `text.replace(/\.md$/, "")`。
    pub fn strip_md_suffix(text: &str) -> String {
        text.strip_suffix(".md").unwrap_or(text).to_owned()
    }

    /// `Array.prototype.sort()` 的默认比较：按 UTF-16 码元。
    pub fn cmp_utf16(left: &str, right: &str) -> Ordering {
        left.encode_utf16().cmp(right.encode_utf16())
    }

    /// `new Date(number).getTime()`：`TimeClip` 截断到整数毫秒，越界是 `NaN`。
    pub fn date_from_number(value: f64) -> f64 {
        if !value.is_finite() || value.abs() > 8.64e15 {
            return f64::NAN;
        }
        value.trunc()
    }

    /// `new Date(iso).getTime()`：只实现 ECMA-262 的 Date Time String Format。
    ///
    /// **已知缺口**：带时间但不带时区（`2026-10-06T11:12:20`）在 V8 里按**本地时区**解释，
    /// 这里回 `NaN`（Rust 标准库没有本地时区偏移）。来源里的 `updated_at` / `createdAt`
    /// 一律带 `Z`，正常数据走不到这一支。
    pub fn date_from_iso(text: &str) -> f64 {
        let bytes = text.as_bytes();
        let digits = |from: usize, count: usize| -> Option<i64> {
            let slice = bytes.get(from..from + count)?;
            if !slice.iter().all(|byte| byte.is_ascii_digit()) {
                return None;
            }
            std::str::from_utf8(slice).ok()?.parse().ok()
        };
        if bytes.len() < 4 {
            return f64::NAN;
        }
        let Some(year) = digits(0, 4) else {
            return f64::NAN;
        };
        let mut cursor = 4;
        let mut month = 1i64;
        let mut day = 1i64;
        if bytes.get(cursor) == Some(&b'-') {
            let Some(value) = digits(cursor + 1, 2) else {
                return f64::NAN;
            };
            month = value;
            cursor += 3;
            if bytes.get(cursor) == Some(&b'-') {
                let Some(value) = digits(cursor + 1, 2) else {
                    return f64::NAN;
                };
                day = value;
                cursor += 3;
            }
        }
        let mut hour = 0i64;
        let mut minute = 0i64;
        let mut second = 0i64;
        let mut millis = 0i64;
        let mut has_time = false;
        if bytes.get(cursor) == Some(&b'T') || bytes.get(cursor) == Some(&b' ') {
            // V8 的宽松解析把空格也当分隔符；规范格式是 `T`
            cursor += 1;
            has_time = true;
            let Some(value) = digits(cursor, 2) else {
                return f64::NAN;
            };
            hour = value;
            cursor += 2;
            if bytes.get(cursor) != Some(&b':') {
                return f64::NAN;
            }
            let Some(value) = digits(cursor + 1, 2) else {
                return f64::NAN;
            };
            minute = value;
            cursor += 3;
            if bytes.get(cursor) == Some(&b':') {
                let Some(value) = digits(cursor + 1, 2) else {
                    return f64::NAN;
                };
                second = value;
                cursor += 3;
                if bytes.get(cursor) == Some(&b'.') {
                    let start = cursor + 1;
                    let mut end = start;
                    while end < bytes.len() && bytes[end].is_ascii_digit() {
                        end += 1;
                    }
                    if end == start {
                        return f64::NAN;
                    }
                    let fraction = std::str::from_utf8(&bytes[start..end]).unwrap_or("0");
                    let padded = format!("{fraction:0<3}");
                    millis = padded[..3].parse().unwrap_or(0);
                    cursor = end;
                }
            }
        }
        let mut offset_minutes = 0i64;
        let mut has_offset = false;
        match bytes.get(cursor) {
            None => {}
            Some(b'Z') | Some(b'z') => {
                cursor += 1;
                has_offset = true;
            }
            Some(sign @ (b'+' | b'-')) => {
                let sign = if *sign == b'-' { -1 } else { 1 };
                let Some(hours) = digits(cursor + 1, 2) else {
                    return f64::NAN;
                };
                if bytes.get(cursor + 3) != Some(&b':') {
                    return f64::NAN;
                }
                let Some(minutes) = digits(cursor + 4, 2) else {
                    return f64::NAN;
                };
                offset_minutes = sign * (hours * 60 + minutes);
                cursor += 6;
                has_offset = true;
            }
            Some(_) => return f64::NAN,
        }
        if cursor != bytes.len() {
            return f64::NAN;
        }
        if has_time && !has_offset {
            // 本地时区：不猜，回 NaN（见函数文档）
            return f64::NAN;
        }
        if !(1..=12).contains(&month) || day < 1 || day > days_in_month(year, month) {
            return f64::NAN;
        }
        if hour > 24
            || minute > 59
            || second > 59
            || (hour == 24 && (minute | second | millis) != 0)
        {
            return f64::NAN;
        }
        let days = days_from_civil(year, month, day);
        let total =
            days * 86_400_000 + hour * 3_600_000 + minute * 60_000 + second * 1_000 + millis
                - offset_minutes * 60_000;
        total as f64
    }

    fn is_leap(year: i64) -> bool {
        (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
    }

    fn days_in_month(year: i64, month: i64) -> i64 {
        match month {
            1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
            4 | 6 | 9 | 11 => 30,
            2 if is_leap(year) => 29,
            2 => 28,
            _ => 0,
        }
    }

    /// Howard Hinnant 的 `days_from_civil`：1970-01-01 是 0。
    fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
        let year = if month <= 2 { year - 1 } else { year };
        let era = if year >= 0 { year } else { year - 399 } / 400;
        let year_of_era = year - era * 400;
        let day_of_year = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
        let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
        era * 146_097 + day_of_era - 719_468
    }

    /// `b.getTime() - a.getTime()` 作为比较器：`NaN` 归零（规范要求按 `+0` 处理），
    /// 所以 V8 的稳定排序会保持原有顺序。
    pub fn cmp_descending(left: f64, right: f64) -> Ordering {
        let difference = right - left;
        if difference.is_nan() || difference == 0.0 {
            Ordering::Equal
        } else if difference < 0.0 {
            Ordering::Less
        } else {
            Ordering::Greater
        }
    }

    /// `/<user_query>([\s\S]*?)<\/user_query>/g` 的全部匹配内容。
    pub fn user_queries(text: &str) -> Vec<String> {
        const OPEN: &str = "<user_query>";
        const CLOSE: &str = "</user_query>";
        let mut out = Vec::new();
        let mut cursor = 0usize;
        while let Some(open) = text[cursor..].find(OPEN) {
            let start = cursor + open + OPEN.len();
            let Some(close) = text[start..].find(CLOSE) else {
                break;
            };
            out.push(text[start..start + close].to_owned());
            cursor = start + close + CLOSE.len();
        }
        out
    }
}

// ---------------------------------------------------------------------------
// JSONC（OpenCode 的 opencode.jsonc）
// ---------------------------------------------------------------------------

mod jsonc {
    use super::*;

    fn is_line_terminator(c: char) -> bool {
        matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}')
    }

    /// `/\/\*[\s\S]*?\*\//g` → `""`。
    fn strip_block_comments(raw: &str) -> String {
        let bytes = raw.as_bytes();
        let mut out = String::with_capacity(raw.len());
        let mut index = 0usize;
        while index < bytes.len() {
            if bytes[index] == b'/' && bytes.get(index + 1) == Some(&b'*') {
                let mut end = index + 2;
                let mut closed = None;
                while end + 1 < bytes.len() {
                    if bytes[end] == b'*' && bytes[end + 1] == b'/' {
                        closed = Some(end + 2);
                        break;
                    }
                    end += 1;
                }
                if let Some(next) = closed {
                    index = next;
                    continue;
                }
            }
            let c = raw[index..].chars().next().unwrap_or('\0');
            out.push(c);
            index += c.len_utf8();
        }
        out
    }

    /// `/(^|[^:"\\])\/\/.*$/gm` → `"$1"`：前缀字符（行首则为空）必须保留。
    fn strip_line_comments(raw: &str) -> String {
        let chars: Vec<char> = raw.chars().collect();
        let mut out = String::with_capacity(raw.len());
        let mut index = 0usize;
        while index < chars.len() {
            let at_line_start = index == 0 || is_line_terminator(chars[index - 1]);
            let starts_comment =
                chars.get(index) == Some(&'/') && chars.get(index + 1) == Some(&'/');
            if at_line_start && starts_comment {
                index = line_end(&chars, index + 2);
                continue;
            }
            // `[^:"\\]` 匹配单个码元；代理对整体算一个也等价（都要原样吐回去）
            let c = chars[index];
            let next_is_comment =
                chars.get(index + 1) == Some(&'/') && chars.get(index + 2) == Some(&'/');
            if next_is_comment && !matches!(c, ':' | '"' | '\\') {
                out.push(c);
                index = line_end(&chars, index + 3);
                continue;
            }
            out.push(c);
            index += 1;
        }
        out
    }

    fn line_end(chars: &[char], from: usize) -> usize {
        let mut index = from;
        while index < chars.len() && !is_line_terminator(chars[index]) {
            index += 1;
        }
        index
    }

    /// `/,(\s*[}\]])/g` → `"$1"`。
    fn strip_trailing_commas(raw: &str) -> String {
        let chars: Vec<char> = raw.chars().collect();
        let mut out = String::with_capacity(raw.len());
        let mut index = 0usize;
        while index < chars.len() {
            if chars[index] == ',' {
                let mut end = index + 1;
                while end < chars.len() && is_js_space(chars[end]) {
                    end += 1;
                }
                if matches!(chars.get(end), Some('}') | Some(']')) {
                    index += 1;
                    continue;
                }
            }
            out.push(chars[index]);
            index += 1;
        }
        out
    }

    /// 宽容解析：先按纯 JSON 试，失败再剥注释与尾逗号重试；还是失败回 `undefined`。
    pub fn parse(raw: &str) -> Option<Value> {
        if let Ok(value) = serde_json::from_str::<Value>(raw) {
            return Some(value);
        }
        let stripped = strip_trailing_commas(&strip_line_comments(&strip_block_comments(raw)));
        serde_json::from_str::<Value>(&stripped).ok()
    }
}

// ---------------------------------------------------------------------------
// node:sqlite
// ---------------------------------------------------------------------------

mod sqlite {
    use super::*;
    use rusqlite::types::ValueRef;
    use rusqlite::{Connection, OpenFlags};

    /// `node:sqlite` 交给 JS 的一个单元格。
    #[derive(Debug, Clone, PartialEq)]
    pub enum Cell {
        Null,
        Integer(i64),
        Real(f64),
        Text(String),
        /// BLOB 在 JS 里是 `Uint8Array`。
        Blob(Vec<u8>),
    }

    /// `node:sqlite` 的 `Number.isSafeInteger` 边界：超出就抛 `RangeError`。
    const MAX_SAFE_INTEGER: i64 = 9_007_199_254_740_991;

    impl Cell {
        pub fn as_f64(&self) -> Option<f64> {
            match self {
                Cell::Integer(value) => Some(*value as f64),
                Cell::Real(value) => Some(*value),
                _ => None,
            }
        }

        /// `String(value)`。
        pub fn to_js_string(&self) -> String {
            match self {
                Cell::Null => "null".to_owned(),
                Cell::Integer(value) => value.to_string(),
                Cell::Real(value) => js::number_to_string(*value),
                Cell::Text(text) => text.clone(),
                Cell::Blob(bytes) => bytes
                    .iter()
                    .map(|byte| byte.to_string())
                    .collect::<Vec<_>>()
                    .join(","),
            }
        }

        /// `value?.trim()`：`null` 走可选链短路，其它非字符串一律是 TypeError。
        pub fn opt_trim(&self) -> Result<Option<String>, ()> {
            match self {
                Cell::Null => Ok(None),
                Cell::Text(text) => Ok(Some(trim_js(text).to_owned())),
                _ => Err(()),
            }
        }

        /// `value.slice(start, end)`：字符串按 UTF-16，`Uint8Array` 按字节。
        pub fn slice(&self, start: isize, end: Option<isize>) -> Result<String, ()> {
            match self {
                Cell::Text(text) => Ok(js::slice(text, start, end)),
                Cell::Blob(bytes) => {
                    let len = bytes.len() as isize;
                    let resolve = |index: isize| -> isize {
                        let resolved = if index < 0 { len + index } else { index };
                        resolved.clamp(0, len)
                    };
                    let from = resolve(start) as usize;
                    let to = end.map(resolve).unwrap_or(len).max(from as isize) as usize;
                    Ok(bytes[from..to]
                        .iter()
                        .map(|byte| byte.to_string())
                        .collect::<Vec<_>>()
                        .join(","))
                }
                _ => Err(()),
            }
        }

        /// `value.replace(/^prefix/, "")`：只有字符串有这个方法。
        pub fn strip_prefix(&self, prefix: &str) -> Result<String, ()> {
            match self {
                Cell::Text(text) => Ok(js::strip_prefix_once(text, prefix)),
                _ => Err(()),
            }
        }
    }

    /// 一条 `SELECT` 的全部结果。`node:sqlite` 的 `.all()` 是**整批**转换的：
    /// 任何一行任何一列转不了（整数超出安全范围），整条 `.all()` 就抛。
    pub struct Rows {
        names: Vec<String>,
        rows: Vec<Vec<Cell>>,
    }

    impl Rows {
        pub fn len(&self) -> usize {
            self.rows.len()
        }

        pub fn iter(&self) -> impl Iterator<Item = Row<'_>> {
            self.rows.iter().map(|values| Row { rows: self, values })
        }
    }

    pub struct Row<'a> {
        rows: &'a Rows,
        values: &'a [Cell],
    }

    impl Row<'_> {
        pub fn cell(&self, name: &str) -> &Cell {
            let index = self
                .rows
                .names
                .iter()
                .position(|candidate| candidate == name)
                .unwrap_or_else(|| panic!("column `{name}` is missing from the SELECT list"));
            &self.values[index]
        }
    }

    /// `openReadOnlyDb`：缺库 / 打不开一律 `None`，调用方降级。
    pub fn open_read_only(path: &Path) -> Option<Connection> {
        if !exists(path) {
            return None;
        }
        Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .ok()
    }

    /// `db.prepare(sql).all()`。任何失败（库损坏、表不存在、值转不了）都回 `Err`。
    pub fn query_all(connection: &Connection, sql: &str) -> Result<Rows, ()> {
        let mut statement = connection.prepare(sql).map_err(|_| ())?;
        let names: Vec<String> = statement
            .column_names()
            .iter()
            .map(|name| (*name).to_owned())
            .collect();
        let mut rows = Vec::new();
        let mut cursor = statement.query([]).map_err(|_| ())?;
        while let Some(row) = cursor.next().map_err(|_| ())? {
            let mut values = Vec::with_capacity(names.len());
            for index in 0..names.len() {
                let value = row.get_ref(index).map_err(|_| ())?;
                values.push(match value {
                    ValueRef::Null => Cell::Null,
                    ValueRef::Integer(number) => {
                        if !(-MAX_SAFE_INTEGER..=MAX_SAFE_INTEGER).contains(&number) {
                            return Err(());
                        }
                        Cell::Integer(number)
                    }
                    ValueRef::Real(number) => Cell::Real(number),
                    // node:sqlite 用 U+FFFD 补坏字节，rusqlite 的 `to_str` 会报错
                    ValueRef::Text(bytes) => {
                        Cell::Text(String::from_utf8_lossy(bytes).into_owned())
                    }
                    ValueRef::Blob(bytes) => Cell::Blob(bytes.to_vec()),
                });
            }
            rows.push(values);
        }
        Ok(Rows { names, rows })
    }
}

// ---------------------------------------------------------------------------
// zstd 多帧
// ---------------------------------------------------------------------------

mod zstdframes {
    use zstd::zstd_safe::{DCtx, InBuffer, OutBuffer};

    const ZSTD_MAGIC: [u8; 4] = [0x28, 0xb5, 0x2f, 0xfd];

    /// `zstdDecompressSync(buf)`：**只解第一帧**，帧后面的数据一律忽略；
    /// 空输入 / 坏输入 / 截断的帧都抛。
    fn decompress_first_frame(input: &[u8]) -> Option<Vec<u8>> {
        let mut context = DCtx::try_create()?;
        let mut out = Vec::new();
        let mut input_buffer = InBuffer::around(input);
        let mut chunk = vec![0u8; 64 * 1024];
        loop {
            let mut output_buffer = OutBuffer::around(&mut chunk[..]);
            let expected = context
                .decompress_stream(&mut output_buffer, &mut input_buffer)
                .ok()?;
            let produced = output_buffer.pos();
            out.extend_from_slice(&chunk[..produced]);
            if expected == 0 {
                // 帧结束：和 Node 一样，尾随数据不参与
                return Some(out);
            }
            if produced == 0 && input_buffer.pos() == input.len() {
                // 输入吃完了帧还没结束 → 截断
                return None;
            }
        }
    }

    /// `zstdDecompressAllFrames`：按魔数切帧逐帧解，帧内出现假魔数时向后扩展重试。
    pub fn decompress_all_frames(buffer: &[u8]) -> String {
        let mut starts = vec![0usize];
        let mut index = 0usize;
        while index < buffer.len() {
            let Some(found) = find_magic(buffer, index + 1) else {
                break;
            };
            starts.push(found);
            index = found;
        }
        let mut parts = String::new();
        for position in 0..starts.len() {
            let mut end = if position + 1 < starts.len() {
                starts[position + 1]
            } else {
                buffer.len()
            };
            loop {
                if let Some(bytes) = decompress_first_frame(&buffer[starts[position]..end]) {
                    parts.push_str(&String::from_utf8_lossy(&bytes));
                    break;
                }
                match find_magic(buffer, end + 1) {
                    Some(next) => end = next,
                    None => {
                        if end >= buffer.len() {
                            // 这一帧丢掉
                            break;
                        }
                        end = buffer.len();
                    }
                }
            }
        }
        parts
    }

    /// `buf.indexOf(ZSTD_MAGIC, from)`；`from` 超过长度就是 `-1`。
    fn find_magic(buffer: &[u8], from: usize) -> Option<usize> {
        if from >= buffer.len() {
            return None;
        }
        buffer[from..]
            .windows(ZSTD_MAGIC.len())
            .position(|window| window == ZSTD_MAGIC)
            .map(|offset| from + offset)
    }
}

// ---------------------------------------------------------------------------
// 磁盘 IO（口径照 Node 的 fs）
// ---------------------------------------------------------------------------

struct Dirent {
    name: String,
    is_dir: bool,
    is_file: bool,
}

fn exists(path: &Path) -> bool {
    std::fs::metadata(path).is_ok()
}

/// `fs.readdir(dir, { withFileTypes: true })`：失败回 `None`（Node 抛，调用方 catch）。
fn read_dirents(dir: &Path) -> Option<Vec<Dirent>> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).ok()? {
        let entry = entry.ok()?;
        let file_type = entry.file_type().ok()?;
        out.push(Dirent {
            name: entry.file_name().to_string_lossy().into_owned(),
            // `Dirent` 走的是 lstat：符号链接 / junction 既不是目录也不是文件
            is_dir: file_type.is_dir(),
            is_file: file_type.is_file(),
        });
    }
    Some(out)
}

/// `fs.readdir(dir)`：只要名字。
fn read_dir_names(dir: &Path) -> Option<Vec<String>> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).ok()? {
        out.push(entry.ok()?.file_name().to_string_lossy().into_owned());
    }
    Some(out)
}

/// `fs.readFile(path, "utf8")`：Node 用 U+FFFD 补坏字节，所以是**有损**解码。
fn read_text_lossy(path: &Path) -> Option<String> {
    std::fs::read(path)
        .ok()
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
}

/// `readJsonFile`：ENOENT 回 `Ok(None)`，其它 IO 失败与 JSON 语法错误回 `Err`。
fn read_json_file(path: &Path) -> Result<Option<Value>, ()> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(()),
    };
    serde_json::from_slice::<Value>(&bytes)
        .map(Some)
        .map_err(|_| ())
}

/// 读文件头 `limit` 字节（Node 的 `handle.read(buf, 0, limit, 0)`）。
fn read_head(path: &Path, limit: usize) -> Option<Vec<u8>> {
    let mut file = File::open(path).ok()?;
    let mut buffer = vec![0u8; limit];
    let mut filled = 0usize;
    while filled < limit {
        match file.read(&mut buffer[filled..]) {
            Ok(0) => break,
            Ok(count) => filled += count,
            Err(_) => break,
        }
    }
    buffer.truncate(filled);
    Some(buffer)
}

fn join(root: &Path, parts: &[&str]) -> PathBuf {
    parts
        .iter()
        .fold(root.to_path_buf(), |acc, part| acc.join(part))
}

/// `path.basename(p)`。
fn basename(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// `path.basename(p, ext)`：整个文件名就等于 `ext` 时**不**剥（Node 的实测口径）。
fn basename_without(path: &Path, ext: &str) -> String {
    let name = basename(path);
    if name.len() > ext.len() && name.ends_with(ext) {
        name[..name.len() - ext.len()].to_owned()
    } else {
        name
    }
}

/// `path.dirname(p)`。
fn dirname(path: &Path) -> PathBuf {
    path.parent().map(Path::to_path_buf).unwrap_or_default()
}

fn now_ms() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs() as f64 * 1e3 + f64::from(elapsed.subsec_nanos()) / 1e6)
        .unwrap_or(0.0)
}

// ---------------------------------------------------------------------------
// 目录遍历（skills / 会话文件 / 记忆文件）
// ---------------------------------------------------------------------------

/// 收集形如 `skills/<name>/SKILL.md` 的一层子目录（`.system` 是 Codex 内置，排除）。
fn find_skill_dirs(roots: &[PathBuf]) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for root in roots {
        if !exists(root) {
            continue;
        }
        walk_for_skills(root, 0, &mut found);
    }
    found
}

fn walk_for_skills(dir: &Path, depth: usize, found: &mut Vec<PathBuf>) {
    let Some(entries) = read_dirents(dir) else {
        return;
    };
    for entry in entries {
        if !entry.is_dir {
            continue;
        }
        if entry.name == "node_modules" || entry.name == ".git" {
            continue;
        }
        let full = dir.join(&entry.name);
        if entry.name == "skills" {
            let Some(children) = read_dirents(&full) else {
                continue;
            };
            for child in children {
                if !child.is_dir || child.name == ".system" {
                    continue;
                }
                let candidate = full.join(&child.name);
                if exists(&candidate.join("SKILL.md")) {
                    found.push(candidate);
                }
            }
        } else if depth < WALK_MAX_DEPTH {
            walk_for_skills(&full, depth + 1, found);
        }
    }
}

/// 递归收集匹配后缀的文件（有深度上限）。
fn walk_files(dir: &Path, depth: usize, suffixes: &[&str], out: &mut Vec<PathBuf>) {
    let Some(entries) = read_dirents(dir) else {
        return;
    };
    for entry in entries {
        let full = dir.join(&entry.name);
        if entry.is_dir {
            if depth < WALK_MAX_DEPTH {
                walk_files(&full, depth + 1, suffixes, out);
            }
        } else if suffixes.iter().any(|suffix| entry.name.ends_with(suffix)) {
            out.push(full);
        }
    }
}

fn list_markdown_files(dir: &Path, exclude: &[&str]) -> Vec<PathBuf> {
    let Some(entries) = read_dirents(dir) else {
        return Vec::new();
    };
    entries
        .into_iter()
        .filter(|entry| {
            entry.is_file && entry.name.ends_with(".md") && !exclude.contains(&entry.name.as_str())
        })
        .map(|entry| dir.join(entry.name))
        .collect()
}

// ---------------------------------------------------------------------------
// MCP 解析（四个来源各一套口径）
// ---------------------------------------------------------------------------

type ParsedSourceMcp = Vec<(String, McpServerEntry)>;

/// Qoder：`settings.json` 的 `mcpServers`，只认 `url` 非空的。
fn mcp_from_qoder_settings(raw: Option<&Value>) -> ParsedSourceMcp {
    let mut out = Vec::new();
    let Some(servers) = raw.and_then(|value| js::get(value, "mcpServers")) else {
        return out;
    };
    if !js::truthy(Some(servers)) || !matches!(servers, Value::Object(_) | Value::Array(_)) {
        return out;
    }
    for (name, config) in js::entries(servers) {
        if !matches!(config, Value::Object(_) | Value::Array(_)) {
            continue;
        }
        if let Some(url) = non_blank_string(js::get(config, "url")) {
            out.push((
                name,
                McpServerEntry {
                    command: None,
                    args: None,
                    env: None,
                    url: Some(url),
                },
            ));
        }
    }
    out
}

/// WorkBuddy：`connectors/default/mcp.json`，`disabled: true` 不算。
fn mcp_from_workbuddy_connectors(raw: Option<&Value>) -> ParsedSourceMcp {
    let mut out = Vec::new();
    let Some(servers) = raw.and_then(|value| js::get(value, "mcpServers")) else {
        return out;
    };
    if !js::truthy(Some(servers)) || !matches!(servers, Value::Object(_) | Value::Array(_)) {
        return out;
    }
    for (name, config) in js::entries(servers) {
        if !matches!(config, Value::Object(_) | Value::Array(_)) {
            continue;
        }
        if js::get(config, "disabled") == Some(&Value::Bool(true)) {
            continue;
        }
        if let Some(url) = non_blank_string(js::get(config, "url")) {
            out.push((
                name,
                McpServerEntry {
                    command: None,
                    args: None,
                    env: None,
                    url: Some(url),
                },
            ));
        }
    }
    out
}

/// OpenCode：`mcp.servers`，`local`（command 数组）/ `remote`（url），`disabled` 不算。
fn mcp_from_opencode_config(raw: Option<&Value>) -> ParsedSourceMcp {
    let mut out = Vec::new();
    let servers = raw
        .and_then(|value| js::get(value, "mcp"))
        .and_then(|mcp| js::get(mcp, "servers"));
    let Some(servers) = servers else {
        return out;
    };
    if !js::truthy(Some(servers)) || !matches!(servers, Value::Object(_) | Value::Array(_)) {
        return out;
    }
    for (name, config) in js::entries(servers) {
        if !matches!(config, Value::Object(_) | Value::Array(_)) {
            continue;
        }
        if js::get(config, "disabled") == Some(&Value::Bool(true)) {
            continue;
        }
        let kind = js::get(config, "type");
        if kind == Some(&Value::String("remote".to_owned())) {
            if let Some(url) = non_blank_string(js::get(config, "url")) {
                out.push((
                    name,
                    McpServerEntry {
                        command: None,
                        args: None,
                        env: None,
                        url: Some(url),
                    },
                ));
                continue;
            }
        }
        if kind == Some(&Value::String("local".to_owned()))
            && let Some(Value::Array(command)) = js::get(config, "command")
        {
            let parts: Vec<String> = command
                .iter()
                .filter_map(|part| match part {
                    Value::String(text) => Some(text.clone()),
                    _ => None,
                })
                .collect();
            let Some((head, tail)) = parts.split_first() else {
                continue;
            };
            if head.is_empty() {
                continue;
            }
            let environment = js::get(config, "environment");
            // `c.environment && typeof c.environment === "object"`：数组也算对象。
            // 对象要按 JS 的键序重排（数组索引键按数值升序在前），`JSON.stringify` 才逐字节一样。
            let env = match environment {
                Some(Value::Object(map)) => {
                    let ordered = js::entries(&Value::Object(map.clone()))
                        .into_iter()
                        .map(|(key, value)| (key, value.clone()))
                        .collect();
                    Some(Value::Object(ordered))
                }
                Some(Value::Array(items)) => Some(Value::Array(items.clone())),
                _ => None,
            };
            out.push((
                name,
                McpServerEntry {
                    command: Some(head.clone()),
                    args: (!tail.is_empty()).then(|| tail.to_vec()),
                    env,
                    url: None,
                },
            ));
        }
    }
    out
}

/// Codex：`config.toml` 的 `mcp_servers`，`enabled = false` 不算。
fn mcp_from_codex_toml(raw: Option<&Value>) -> ParsedSourceMcp {
    let mut out = Vec::new();
    let Some(servers) = raw.and_then(|value| js::get(value, "mcp_servers")) else {
        return out;
    };
    if !js::truthy(Some(servers)) || !matches!(servers, Value::Object(_) | Value::Array(_)) {
        return out;
    }
    for (name, config) in js::entries(servers) {
        // `!cfg || typeof cfg !== "object" || Array.isArray(cfg)`
        if !js::truthy(Some(config)) || !matches!(config, Value::Object(_)) {
            continue;
        }
        if js::get(config, "enabled") == Some(&Value::Bool(false)) {
            continue;
        }
        if let Some(command) = non_blank_string(js::get(config, "command")) {
            let args = match js::get(config, "args") {
                Some(Value::Array(items)) => Some(
                    items
                        .iter()
                        .filter_map(|item| match item {
                            Value::String(text) => Some(text.clone()),
                            _ => None,
                        })
                        .collect(),
                ),
                _ => None,
            };
            let env = match js::get(config, "env") {
                Some(Value::Object(map)) => Some(Value::Object(
                    js::entries(&Value::Object(map.clone()))
                        .into_iter()
                        .filter(|(_, value)| matches!(value, Value::String(_)))
                        .map(|(key, value)| (key, value.clone()))
                        .collect(),
                )),
                _ => None,
            };
            out.push((
                name,
                McpServerEntry {
                    command: Some(command),
                    args,
                    env,
                    url: None,
                },
            ));
        } else if let Some(url) = non_blank_string(js::get(config, "url")) {
            out.push((
                name,
                McpServerEntry {
                    command: None,
                    args: None,
                    env: None,
                    url: Some(url),
                },
            ));
        }
    }
    out
}

/// `typeof value === "string" && value.trim()`。
fn non_blank_string(value: Option<&Value>) -> Option<String> {
    match value {
        Some(Value::String(text)) if !trim_js(text).is_empty() => Some(text.clone()),
        _ => None,
    }
}

/// `smol-toml` 的解析结果 → JS 值。Datetime 在 JS 里是个对象（`TomlDate`），
/// 这里给一个空对象：`typeof === "object"` 且不是数组，够用。
fn toml_to_js(value: &toml::Value) -> Value {
    match value {
        toml::Value::String(text) => Value::String(text.clone()),
        toml::Value::Integer(number) => Value::Number((*number).into()),
        toml::Value::Float(number) => serde_json::Number::from_f64(*number)
            .map(Value::Number)
            .unwrap_or(Value::Null),
        toml::Value::Boolean(flag) => Value::Bool(*flag),
        toml::Value::Datetime(_) => Value::Object(Map::new()),
        toml::Value::Array(items) => Value::Array(items.iter().map(toml_to_js).collect()),
        toml::Value::Table(table) => Value::Object(
            table
                .iter()
                .map(|(key, item)| (key.clone(), toml_to_js(item)))
                .collect(),
        ),
    }
}

/// `parseToml(await fs.readFile(path, "utf8"))`，任何失败都是「解析失败」。
fn read_codex_toml(root: &Path) -> Option<Value> {
    let text = read_text_lossy(&root.join("config.toml"))?;
    text.parse::<toml::Table>()
        .ok()
        .map(|table| toml_to_js(&toml::Value::Table(table)))
}

// ---------------------------------------------------------------------------
// 会话元数据
// ---------------------------------------------------------------------------

/// plan 里 tasks 项的排序键（`session.createdAt.getTime()`）与标题。
struct ConversationMeta {
    key: String,
    title: String,
    created_at: f64,
}

fn qoder_app_db_path(home_dir: &Path, app_id: AppId) -> PathBuf {
    let relative = app_id
        .qoder_app_db()
        .expect("only qoder-like apps have a desktop database");
    relative
        .components()
        .fold(home_dir.to_path_buf(), |acc, part| acc.join(part))
}

/// Qoder 系：桌面端 `main.sqlite`；sideChat / 自动化执行会话不导。
fn qoder_conversation_metas(home_dir: &Path, app_id: AppId) -> Vec<ConversationMeta> {
    let Some(connection) = sqlite::open_read_only(&qoder_app_db_path(home_dir, app_id)) else {
        return Vec::new();
    };
    let Ok(rows) = sqlite::query_all(
        &connection,
        "SELECT session_id, title, cwd, created_at FROM chat_sessions WHERE session_kind = 'standard'",
    ) else {
        return Vec::new();
    };
    // `rows.map(...)`：任何一行抛 TypeError，整批作废（返回空）
    let mut out = Vec::with_capacity(rows.len());
    for row in rows.iter() {
        let session_id = row.cell("session_id");
        let title = match row.cell("title").opt_trim() {
            Ok(Some(title)) if !title.is_empty() => title,
            Ok(_) => match session_id.slice(0, Some(8)) {
                Ok(head) => format!("Qoder session {head}"),
                // 标题为空 + session_id 不是字符串 → `.slice` 抛
                Err(()) => return Vec::new(),
            },
            Err(()) => return Vec::new(),
        };
        let created_at = match row.cell("created_at").as_f64() {
            Some(number) => js::date_from_number(number),
            None => now_ms(),
        };
        out.push(ConversationMeta {
            key: format!("qoder-chat:{}", session_id.to_js_string()),
            title,
            created_at,
        });
    }
    out
}

/// ZCode：`~/.zcode/cli/db/db.sqlite`；子代理会话与已删除会话不导。
fn zcode_conversation_metas(home_dir: &Path) -> Vec<ConversationMeta> {
    let db_path = join(home_dir, &[".zcode", "cli", "db", "db.sqlite"]);
    let Some(connection) = sqlite::open_read_only(&db_path) else {
        return Vec::new();
    };
    let Ok(rows) = sqlite::query_all(
        &connection,
        "SELECT id, title, directory, time_created FROM session \
         WHERE parent_id IS NULL AND time_deleted IS NULL AND task_type = 'interactive'",
    ) else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(rows.len());
    for row in rows.iter() {
        let id = row.cell("id");
        let title = match row.cell("title").opt_trim() {
            Ok(Some(title)) if !title.is_empty() => title,
            Ok(_) => match id
                .strip_prefix("sess_")
                .and_then(|rest| sqlite::Cell::Text(rest).slice(0, Some(8)))
            {
                Ok(head) => format!("ZCode session {head}"),
                Err(()) => return Vec::new(),
            },
            Err(()) => return Vec::new(),
        };
        let created_at = match row.cell("time_created").as_f64() {
            Some(number) => js::date_from_number(number),
            None => now_ms(),
        };
        out.push(ConversationMeta {
            key: format!("zcode-chat:{}", id.to_js_string()),
            title,
            created_at,
        });
    }
    out
}

/// OpenCode：桌面端 v2 库优先，旧版 CLI 库兜底。
fn opencode_conversation_metas(home_dir: &Path) -> Vec<ConversationMeta> {
    let mut out: Vec<ConversationMeta> = Vec::new();
    let data_db_path = join(home_dir, &[".local", "share", "opencode", "opencode.db"]);
    if let Some(connection) = sqlite::open_read_only(&data_db_path)
        && let Ok(rows) = sqlite::query_all(
            &connection,
            "SELECT id, title, directory, time_created FROM session_v2 WHERE parent_id IS NULL",
        )
    {
        for row in rows.iter() {
            let id = row.cell("id");
            let title = match row.cell("title").opt_trim() {
                Ok(Some(title)) if !title.is_empty() => title,
                Ok(_) => match id.slice(-8, None) {
                    Ok(tail) => format!("OpenCode session {tail}"),
                    Err(()) => break,
                },
                Err(()) => break,
            };
            let created_at = match row.cell("time_created").as_f64() {
                Some(number) => js::date_from_number(number),
                None => now_ms(),
            };
            out.push(ConversationMeta {
                key: format!("opencode-chat:{}", id.to_js_string()),
                title,
                created_at,
            });
        }
    }
    if !out.is_empty() {
        return out;
    }
    let config_db_path = join(home_dir, &[".config", "opencode", "opencode.db"]);
    let Some(connection) = sqlite::open_read_only(&config_db_path) else {
        return Vec::new();
    };
    let Ok(rows) = sqlite::query_all(
        &connection,
        "SELECT id, title, directory, time_created FROM session WHERE parent_id IS NULL",
    ) else {
        return Vec::new();
    };
    for row in rows.iter() {
        let id = row.cell("id");
        let title = match row.cell("title").opt_trim() {
            Ok(Some(title)) if !title.is_empty() => title,
            Ok(_) => match id.slice(0, Some(8)) {
                Ok(head) => format!("OpenCode session {head}"),
                Err(()) => return Vec::new(),
            },
            Err(()) => return Vec::new(),
        };
        let created_at = match row.cell("time_created").as_f64() {
            Some(number) => js::date_from_number(number),
            None => now_ms(),
        };
        out.push(ConversationMeta {
            key: format!("opencode-chat:{}", id.to_js_string()),
            title,
            created_at,
        });
    }
    out
}

/// WorkBuddy 系对话正文：`~/.workbuddy[.ai]/projects/<项目>/<会话id>.jsonl`。
fn workbuddy_conversation_files(home_dir: &Path, app_id: AppId) -> Vec<PathBuf> {
    let root = home_dir.join(app_id.workbuddy_root());
    let projects_dir = root.join("projects");
    let Some(project_dirs) = read_dirents(&projects_dir) else {
        return Vec::new();
    };
    let mut files = Vec::new();
    for entry in project_dirs {
        if !entry.is_dir {
            continue;
        }
        let dir = projects_dir.join(&entry.name);
        for name in read_dir_names(&dir).unwrap_or_default() {
            if name.ends_with(".jsonl") {
                files.push(dir.join(name));
            }
        }
    }
    files.sort_by(|left, right| js::cmp_utf16(&left.to_string_lossy(), &right.to_string_lossy()));
    files
}

/// WorkBuddy jsonl 行 → 消息正文（peek 只需要 user 消息的正文）。
fn workbuddy_line_to_user_text(line: &str) -> Option<String> {
    if trim_js(line).is_empty() {
        return None;
    }
    let entry: Value = serde_json::from_str(line).ok()?;
    if js::get(&entry, "type") != Some(&Value::String("message".to_owned())) {
        return None;
    }
    let role = js::get(&entry, "role");
    if role != Some(&Value::String("user".to_owned()))
        && role != Some(&Value::String("assistant".to_owned()))
    {
        return None;
    }
    let joined = match js::get(&entry, "content") {
        Some(Value::Array(parts)) => parts
            .iter()
            .map(|part| match js::get(part, "text") {
                Some(Value::String(text)) => text.clone(),
                _ => String::new(),
            })
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    };
    let joined = trim_js(&joined).to_owned();
    if joined.is_empty() {
        return None;
    }
    if role == Some(&Value::String("user".to_owned())) {
        if !js::starts_with_tag(&joined) {
            return Some(clip_message(&joined));
        }
        let queries: Vec<String> = js::user_queries(&joined)
            .into_iter()
            .map(|query| trim_js(&query).to_owned())
            .filter(|query| !query.is_empty())
            .collect();
        if queries.is_empty() {
            return None;
        }
        return Some(clip_message(&queries.join("\n\n")));
    }
    Some(clip_message(&joined))
}

/// 无库兜底：从 jsonl 头部找首条真实 user 文本当标题，并带上该行时间戳。
fn peek_workbuddy_conversation(file_path: &Path) -> Option<(String, f64)> {
    let head = read_head(file_path, PEEK_BYTES)?;
    let text = String::from_utf8_lossy(&head);
    for line in js::split_lines(&text) {
        if trim_js(line).is_empty() {
            continue;
        }
        let Ok(entry) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(content) = workbuddy_line_to_user_text(line) else {
            continue;
        };
        let is_user = js::get(&entry, "role") == Some(&Value::String("user".to_owned()));
        if !is_user {
            continue;
        }
        let timestamp = match js::get(&entry, "timestamp") {
            Some(Value::Number(number)) => number.as_f64().unwrap_or(0.0),
            _ => 0.0,
        };
        let title = js::slice(&js::collapse_whitespace(&content), 0, Some(40));
        return Some((title, timestamp));
    }
    None
}

/// 会话标题 / 时间优先取 `workbuddy[.ai].db` 的 `sessions` 表；库不可用时走文件兜底。
fn workbuddy_conversation_metas(
    home_dir: &Path,
    app_id: AppId,
    files: &[PathBuf],
) -> Vec<ConversationMeta> {
    struct DbMeta {
        title: String,
        created_at: f64,
    }
    let root = home_dir.join(app_id.workbuddy_root());
    let connection = sqlite::open_read_only(&root.join("workbuddy.db"));
    let mut meta_by_id: Vec<(sqlite::Cell, DbMeta)> = Vec::new();
    if let Some(connection) = &connection
        && let Ok(rows) = sqlite::query_all(
            connection,
            "SELECT id, COALESCE(NULLIF(custom_title, ''), title) AS title, cwd, created_at \
             FROM sessions WHERE deleted_at IS NULL",
        )
    {
        // 库结构变化 → 半路抛也保留已经读到的行（Node 的 for 循环就是这样）
        for row in rows.iter() {
            let Ok(title) = row.cell("title").opt_trim() else {
                break;
            };
            let created_at = row.cell("created_at").as_f64().unwrap_or(0.0);
            // Map 的键是**原始值**：整数 id 永远匹配不上文件名字符串
            let id = row.cell("id").clone();
            let meta = DbMeta {
                title: title.unwrap_or_default(),
                created_at,
            };
            match meta_by_id.iter_mut().find(|(key, _)| *key == id) {
                Some(slot) => slot.1 = meta,
                None => meta_by_id.push((id, meta)),
            }
        }
    }
    // 库可用时只导库里未删除的会话；不可用才按文件全量兜底
    let candidates: Vec<&PathBuf> = if connection.is_some() {
        files
            .iter()
            .filter(|file| {
                let id = basename_without(file, ".jsonl");
                meta_by_id
                    .iter()
                    .any(|(key, _)| *key == sqlite::Cell::Text(id.clone()))
            })
            .collect()
    } else {
        files.iter().collect()
    };

    let mut out = Vec::with_capacity(candidates.len());
    for file_path in candidates {
        let id = basename_without(file_path, ".jsonl");
        let meta = meta_by_id
            .iter()
            .find(|(key, _)| *key == sqlite::Cell::Text(id.clone()))
            .map(|(_, meta)| meta);
        let peek = match meta {
            Some(meta) if !meta.title.is_empty() => None,
            _ => peek_workbuddy_conversation(file_path),
        };
        let stat_ms = std::fs::metadata(file_path)
            .ok()
            .and_then(|metadata| mtime_ms(&metadata))
            .unwrap_or(0.0);
        let raw = meta
            .map(|meta| meta.created_at)
            .filter(|value| *value != 0.0)
            .or_else(|| {
                peek.as_ref()
                    .map(|(_, timestamp)| *timestamp)
                    .filter(|v| *v != 0.0)
            })
            .or_else(|| (stat_ms != 0.0).then_some(stat_ms))
            .unwrap_or_else(now_ms);
        let title = meta
            .map(|meta| meta.title.clone())
            .filter(|title| !title.is_empty())
            .or_else(|| peek.as_ref().map(|(title, _)| title.clone()))
            .unwrap_or_else(|| {
                format!(
                    "{} session {}",
                    app_id.workbuddy_label(),
                    js::slice(&id, 0, Some(8))
                )
            });
        out.push(ConversationMeta {
            key: format!("{}-chat:{id}", app_id.as_str()),
            title,
            created_at: js::date_from_number(raw),
        });
    }
    out
}

/// 枚举 `~/.dsh/sessions/<项目>/<会话>/session.v4.jsonl.zstd`。
fn dsh_session_files(home_dir: &Path) -> Vec<PathBuf> {
    let sessions_root = home_dir.join(".dsh").join("sessions");
    let Some(project_dirs) = read_dirents(&sessions_root) else {
        return Vec::new();
    };
    let mut files = Vec::new();
    for project in project_dirs {
        if !project.is_dir {
            continue;
        }
        let project_dir = sessions_root.join(&project.name);
        for dir in read_dir_names(&project_dir).unwrap_or_default() {
            let file = project_dir.join(dir).join("session.v4.jsonl.zstd");
            if exists(&file) {
                files.push(file);
            }
        }
    }
    files.sort_by(|left, right| js::cmp_utf16(&left.to_string_lossy(), &right.to_string_lossy()));
    files
}

/// dsh 会话文件（多帧 zstd + JSONL）→ 标题 / 时间 / 是否子代理。
/// 正文消息留给 P3（plan 的响应里没有它）。
fn parse_dsh_session(file_path: &Path) -> Option<(String, f64)> {
    let buffer = std::fs::read(file_path).ok()?;
    let text = zstdframes::decompress_all_frames(&buffer);
    let mut header: Option<Value> = None;
    let mut entries: Vec<Value> = Vec::new();
    for line in js::split_lines(&text) {
        if trim_js(line).is_empty() {
            continue;
        }
        let Ok(entry) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if !matches!(js::get(&entry, "type"), Some(Value::String(_))) {
            continue;
        }
        if js::get(&entry, "type") == Some(&Value::String("session".to_owned())) && header.is_none()
        {
            header = Some(entry.clone());
        }
        entries.push(entry);
    }
    let header = header?;
    if js::get(&header, "origin") == Some(&Value::String("subagent".to_owned()))
        || js::truthy(js::get(&header, "parentSession"))
        || js::get(&header, "delegationDepth")
            .and_then(Value::as_f64)
            .is_some_and(|depth| depth > 0.0)
    {
        return None;
    }
    let mut title = String::new();
    for entry in &entries {
        if js::get(entry, "type") != Some(&Value::String("session/title".to_owned())) {
            continue;
        }
        let Some(data) = js::get(entry, "data") else {
            continue;
        };
        if !js::truthy(Some(data)) {
            continue;
        }
        if let Some(Value::String(text)) = js::get(data, "title")
            && !trim_js(text).is_empty()
        {
            title = trim_js(text).to_owned();
        }
    }
    let created_at = match js::get(&header, "createdAt") {
        Some(Value::Number(number)) => js::date_from_number(number.as_f64().unwrap_or(f64::NAN)),
        _ => now_ms(),
    };
    Some((js::slice(&title, 0, Some(120)), created_at))
}

fn dsh_conversations(home_dir: &Path) -> Vec<ConversationMeta> {
    let mut out = Vec::new();
    for file_path in dsh_session_files(home_dir) {
        let Some((title, created_at)) = parse_dsh_session(&file_path) else {
            continue;
        };
        let id = basename(&dirname(&file_path));
        let title = if title.is_empty() {
            format!(
                "DSH session {}",
                js::slice(&js::strip_prefix_once(&id, "session-"), 0, Some(8))
            )
        } else {
            title
        };
        out.push(ConversationMeta {
            key: format!("dsh-chat:{id}"),
            title,
            created_at,
        });
    }
    out.sort_by(|left, right| js::cmp_descending(left.created_at, right.created_at));
    out
}

// ---------------------------------------------------------------------------
// 来源各自的记忆 / 技能候选
// ---------------------------------------------------------------------------

/// WorkBuddy 记忆候选：`user-*-personal/MEMORY.md` 优先，其次 `memory/*_memory.md`。
fn workbuddy_memory_files(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let personal = read_dirents(root)
        .unwrap_or_default()
        .into_iter()
        .find(|entry| {
            entry.is_dir && entry.name.starts_with("user-") && entry.name.ends_with("-personal")
        });
    if let Some(personal) = personal {
        let candidate = root.join(&personal.name).join(MEMORY_INDEX_NAME);
        if exists(&candidate) {
            out.push(candidate);
        }
    }
    let memory_dir = root.join("memory");
    if let Some(entries) = read_dirents(&memory_dir) {
        for entry in entries {
            if entry.is_file && entry.name.ends_with("_memory.md") && !entry.name.ends_with(".bak")
            {
                out.push(memory_dir.join(entry.name));
            }
        }
    }
    out
}

/// ZCode 记忆：`~/.zcode/cli/memories/projects/<项目>/memory/*.md`（排除索引）。
fn zcode_memory_files(home_dir: &Path) -> Vec<PathBuf> {
    let projects_root = join(home_dir, &[".zcode", "cli", "memories", "projects"]);
    let Some(project_dirs) = read_dirents(&projects_root) else {
        return Vec::new();
    };
    let mut files = Vec::new();
    for entry in project_dirs {
        if !entry.is_dir {
            continue;
        }
        let memory_dir = projects_root.join(&entry.name).join("memory");
        files.extend(list_markdown_files(&memory_dir, &[MEMORY_INDEX_NAME]));
    }
    files
}

struct MemoryCandidate {
    source_path: PathBuf,
    target_name: String,
    index_line: String,
}

/// 从来源 `MEMORY.md` 里找引用该文件的索引行，找不到就用标题兜底。
fn index_line_for(
    source_index: Option<&str>,
    source_name: &str,
    target_name: &str,
    fallback_title: &str,
) -> String {
    if let Some(index) = source_index {
        let needle = format!("({source_name})");
        let matched = js::split_lines(index)
            .into_iter()
            .find(|line| line.contains(&needle));
        if let Some(line) = matched {
            return js::replace_first(line, &needle, &format!("({target_name})"));
        }
    }
    format!("- [{fallback_title}]({target_name})")
}

fn memory_candidates(home_dir: &Path, app_id: AppId) -> Vec<MemoryCandidate> {
    match app_id {
        AppId::Qoder => {
            let source_dir = home_dir.join(".qoder").join("memory");
            let source_index = read_text_lossy(&source_dir.join(MEMORY_INDEX_NAME));
            list_markdown_files(&source_dir, &[MEMORY_INDEX_NAME])
                .into_iter()
                .map(|file_path| {
                    let name = basename(&file_path);
                    MemoryCandidate {
                        index_line: index_line_for(
                            source_index.as_deref(),
                            &name,
                            &name,
                            &js::strip_md_suffix(&name),
                        ),
                        target_name: name,
                        source_path: file_path,
                    }
                })
                .collect()
        }
        AppId::Zcode => zcode_memory_files(home_dir)
            .into_iter()
            .map(|file_path| {
                let name = basename(&file_path);
                let target_name = format!("zcode-{name}");
                let source_index = read_text_lossy(&dirname(&file_path).join(MEMORY_INDEX_NAME));
                MemoryCandidate {
                    index_line: index_line_for(
                        source_index.as_deref(),
                        &name,
                        &target_name,
                        &format!("zcode {}", js::strip_md_suffix(&name)),
                    ),
                    target_name,
                    source_path: file_path,
                }
            })
            .collect(),
        AppId::WorkBuddy | AppId::WorkBuddyAi => {
            let root = home_dir.join(app_id.workbuddy_root());
            workbuddy_memory_files(&root)
                .into_iter()
                .map(|file_path| {
                    let base = basename(&file_path);
                    let target_name = if base == MEMORY_INDEX_NAME {
                        format!("{}-memory.md", app_id.as_str())
                    } else {
                        format!("{}-{base}", app_id.as_str())
                    };
                    MemoryCandidate {
                        index_line: index_line_for(
                            None,
                            &target_name,
                            &target_name,
                            &format!("{} memory", app_id.workbuddy_label()),
                        ),
                        target_name,
                        source_path: file_path,
                    }
                })
                .collect()
        }
        AppId::Codex => {
            let source_dir = home_dir.join(".codex").join("memories");
            let source_index = read_text_lossy(&source_dir.join(MEMORY_INDEX_NAME));
            list_markdown_files(&source_dir, &[MEMORY_INDEX_NAME])
                .into_iter()
                .map(|file_path| {
                    let base = basename(&file_path);
                    let target_name = format!("codex-{base}");
                    MemoryCandidate {
                        index_line: index_line_for(
                            source_index.as_deref(),
                            &base,
                            &target_name,
                            &format!("codex {}", js::strip_md_suffix(&base)),
                        ),
                        target_name,
                        source_path: file_path,
                    }
                })
                .collect()
        }
        AppId::QoderIntl | AppId::OpenCode | AppId::Dsh => Vec::new(),
    }
}

fn skill_source_dirs(home_dir: &Path, app_id: AppId) -> Vec<PathBuf> {
    let roots: Vec<PathBuf> = match app_id {
        AppId::WorkBuddy | AppId::WorkBuddyAi => {
            let root = home_dir.join(app_id.workbuddy_root());
            vec![root.join("plugins").join("cache"), root.join("skills")]
        }
        AppId::Qoder => vec![join(home_dir, &[".qoder", "plugins", "cache"])],
        AppId::Zcode => vec![join(home_dir, &[".zcode", "cli", "plugins", "cache"])],
        AppId::Codex => vec![home_dir.join(".codex").join("skills")],
        AppId::QoderIntl | AppId::OpenCode | AppId::Dsh => Vec::new(),
    };
    find_skill_dirs(&roots)
}

fn source_mcp(home_dir: &Path, app_id: AppId) -> ParsedSourceMcp {
    match app_id {
        AppId::Qoder => {
            let settings = read_json_file(&home_dir.join(".qoder").join("settings.json"))
                .ok()
                .flatten();
            mcp_from_qoder_settings(settings.as_ref())
        }
        AppId::WorkBuddy | AppId::WorkBuddyAi => {
            let path = join(
                &home_dir.join(app_id.workbuddy_root()),
                &["connectors", "default", "mcp.json"],
            );
            let connectors = read_json_file(&path).ok().flatten();
            mcp_from_workbuddy_connectors(connectors.as_ref())
        }
        AppId::OpenCode => {
            let config_root = home_dir.join(".config").join("opencode");
            for name in ["opencode.jsonc", "opencode.json"] {
                let Some(raw) = read_text_lossy(&config_root.join(name)) else {
                    continue;
                };
                return mcp_from_opencode_config(jsonc::parse(&raw).as_ref());
            }
            Vec::new()
        }
        AppId::Codex => {
            let toml = read_codex_toml(&home_dir.join(".codex"));
            mcp_from_codex_toml(toml.as_ref())
        }
        AppId::QoderIntl | AppId::Zcode | AppId::Dsh => Vec::new(),
    }
}

/// `readMeowMcp`：**没有** `.catch()`——`mcp.json` 存在但坏了会让整条 plan 抛出去。
fn read_meow_mcp(meow_root: &Path) -> Result<Value, PlanError> {
    let raw = read_json_file(&meow_root.join("mcp.json")).map_err(|_| PlanError {
        message: format!(
            "Cannot read properties of invalid JSON in {}",
            meow_root.join("mcp.json").display()
        ),
    })?;
    let servers = raw.as_ref().and_then(|value| js::get(value, "mcpServers"));
    Ok(match servers {
        Some(value)
            if js::truthy(Some(value)) && matches!(value, Value::Object(_) | Value::Array(_)) =>
        {
            value.clone()
        }
        _ => Value::Object(Map::new()),
    })
}

// ---------------------------------------------------------------------------
// 探测
// ---------------------------------------------------------------------------

fn not_detected(app_id: AppId) -> ImportSource {
    ImportSource {
        app_id: app_id.as_str(),
        detected: false,
        groups: GroupId::ALL
            .iter()
            .map(|group| ImportSourceGroup {
                id: group.as_str(),
                count: 0,
            })
            .collect(),
    }
}

fn detected(app_id: AppId, counts: [u64; 4]) -> ImportSource {
    ImportSource {
        app_id: app_id.as_str(),
        detected: true,
        groups: GroupId::ALL
            .iter()
            .zip(counts)
            .map(|(group, count)| ImportSourceGroup {
                id: group.as_str(),
                count,
            })
            .collect(),
    }
}

fn detect_qoder_like(home_dir: &Path, app_id: AppId) -> ImportSource {
    if app_id == AppId::Qoder {
        if !exists(&home_dir.join(".qoder")) {
            return not_detected(app_id);
        }
    } else if !exists(&qoder_app_db_path(home_dir, app_id)) {
        return not_detected(app_id);
    }
    let (mut mcp, mut memory, mut skills) = (0u64, 0u64, 0u64);
    if app_id == AppId::Qoder {
        let root = home_dir.join(".qoder");
        let settings = read_json_file(&root.join("settings.json")).ok().flatten();
        mcp = mcp_from_qoder_settings(settings.as_ref()).len() as u64;
        memory = list_markdown_files(&root.join("memory"), &[MEMORY_INDEX_NAME]).len() as u64;
        skills = find_skill_dirs(&[root.join("plugins").join("cache")]).len() as u64;
    }
    let tasks = qoder_conversation_metas(home_dir, app_id).len() as u64;
    detected(app_id, [mcp, memory, skills, tasks])
}

fn detect_workbuddy_like(home_dir: &Path, app_id: AppId) -> ImportSource {
    let root = home_dir.join(app_id.workbuddy_root());
    if !exists(&root) {
        return not_detected(app_id);
    }
    let connectors = read_json_file(&join(&root, &["connectors", "default", "mcp.json"]))
        .ok()
        .flatten();
    let mcp = mcp_from_workbuddy_connectors(connectors.as_ref()).len() as u64;
    let memory = workbuddy_memory_files(&root).len() as u64;
    let skills =
        find_skill_dirs(&[root.join("plugins").join("cache"), root.join("skills")]).len() as u64;
    let files = workbuddy_conversation_files(home_dir, app_id);
    let tasks = workbuddy_conversation_metas(home_dir, app_id, &files).len() as u64;
    detected(app_id, [mcp, memory, skills, tasks])
}

fn detect_zcode(home_dir: &Path) -> ImportSource {
    let root = home_dir.join(".zcode");
    if !exists(&root) {
        return not_detected(AppId::Zcode);
    }
    let memory = zcode_memory_files(home_dir).len() as u64;
    let skills = find_skill_dirs(&[join(&root, &["cli", "plugins", "cache"])]).len() as u64;
    let tasks = zcode_conversation_metas(home_dir).len() as u64;
    detected(AppId::Zcode, [0, memory, skills, tasks])
}

fn detect_opencode(home_dir: &Path) -> ImportSource {
    let config_root = home_dir.join(".config").join("opencode");
    let data_db = join(home_dir, &[".local", "share", "opencode", "opencode.db"]);
    if !exists(&config_root) && !exists(&data_db) {
        return not_detected(AppId::OpenCode);
    }
    let mut mcp = 0u64;
    for name in ["opencode.jsonc", "opencode.json"] {
        let Some(raw) = read_text_lossy(&config_root.join(name)) else {
            continue;
        };
        mcp = mcp_from_opencode_config(jsonc::parse(&raw).as_ref()).len() as u64;
        break;
    }
    let tasks = opencode_conversation_metas(home_dir).len() as u64;
    detected(AppId::OpenCode, [mcp, 0, 0, tasks])
}

fn detect_dsh(home_dir: &Path) -> ImportSource {
    if !exists(&home_dir.join(".dsh")) {
        return not_detected(AppId::Dsh);
    }
    let tasks = dsh_conversations(home_dir).len() as u64;
    detected(AppId::Dsh, [0, 0, 0, tasks])
}

fn detect_codex(root: &Path) -> ImportSource {
    if !exists(root) {
        return not_detected(AppId::Codex);
    }
    let mcp = mcp_from_codex_toml(read_codex_toml(root).as_ref()).len() as u64;
    let memory = list_markdown_files(&root.join("memories"), &[MEMORY_INDEX_NAME]).len() as u64;
    let skills = find_skill_dirs(&[root.join("skills")]).len() as u64;
    let mut session_files = Vec::new();
    walk_files(
        &root.join("sessions"),
        0,
        &[".jsonl", ".jsonl.zst"],
        &mut session_files,
    );
    detected(
        AppId::Codex,
        [mcp, memory, skills, session_files.len() as u64],
    )
}

/// `GET /import/sources` 的全部内容。
pub fn detect_sources(home_dir: &Path) -> Vec<ImportSource> {
    vec![
        detect_qoder_like(home_dir, AppId::Qoder),
        detect_qoder_like(home_dir, AppId::QoderIntl),
        detect_workbuddy_like(home_dir, AppId::WorkBuddy),
        detect_workbuddy_like(home_dir, AppId::WorkBuddyAi),
        detect_zcode(home_dir),
        detect_opencode(home_dir),
        detect_dsh(home_dir),
        detect_codex(&home_dir.join(".codex")),
    ]
}

// ---------------------------------------------------------------------------
// plan
// ---------------------------------------------------------------------------

/// 已导入任务记录的来源 key 集合：直接读会话文件头里的 `description`。
fn imported_task_keys(sessions_dir: &Path) -> HashSet<String> {
    let mut keys = HashSet::new();
    let Some(names) = read_dir_names(sessions_dir) else {
        return keys;
    };
    for name in names.into_iter().filter(|name| name.ends_with(".jsonl")) {
        let Some(head) = read_head(&sessions_dir.join(name), SESSION_HEADER_BYTES) else {
            continue;
        };
        let text = String::from_utf8_lossy(&head);
        let Some(first_line) = js::split_lines(&text).into_iter().next() else {
            continue;
        };
        let Ok(header) = serde_json::from_str::<Value>(first_line) else {
            continue;
        };
        if js::get(&header, "type") == Some(&Value::String("session".to_owned()))
            && let Some(Value::String(description)) = js::get(&header, "description")
        {
            keys.insert(description.clone());
        }
    }
    keys
}

struct CodexIndexLine {
    thread_name: Option<Value>,
    updated_at: Option<Value>,
}

/// `session_index.jsonl` → `id → { thread_name?, updated_at? }`（坏行忽略，后写的覆盖先写的）。
fn parse_codex_sessions(root: &Path) -> (Vec<(String, CodexIndexLine)>, Vec<PathBuf>) {
    let content = read_text_lossy(&root.join("session_index.jsonl")).unwrap_or_default();
    let mut index: Vec<(String, CodexIndexLine)> = Vec::new();
    for line in js::split_lines(&content) {
        if trim_js(line).is_empty() {
            continue;
        }
        let Ok(parsed) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(Value::String(id)) = js::get(&parsed, "id") else {
            continue;
        };
        let entry = CodexIndexLine {
            thread_name: js::get(&parsed, "thread_name").cloned(),
            updated_at: js::get(&parsed, "updated_at").cloned(),
        };
        match index.iter_mut().find(|(key, _)| key == id) {
            Some(slot) => slot.1 = entry,
            None => index.push((id.clone(), entry)),
        }
    }
    let mut files = Vec::new();
    walk_files(
        &root.join("sessions"),
        0,
        &[".jsonl", ".jsonl.zst"],
        &mut files,
    );
    (index, files)
}

/// `rollout-<timestamp>-<uuid>.jsonl[.zst]` → 末尾 36 位 uuid。
fn codex_id_from_file_name(file_path: &Path) -> Option<String> {
    let base = basename(file_path);
    let base = js::strip_suffix_once(&base, ".zst");
    let base = js::strip_suffix_once(&base, ".jsonl");
    if js::utf16_len(&base) < 36 {
        return None;
    }
    // 切在代理对中间时 Node 留下孤立代理，正则不匹配 → null；这里同样判否
    if js::splits_surrogate_pair(&base, -36, None) {
        return None;
    }
    let id = js::slice(&base, -36, None);
    js::is_uuid_like(&id).then_some(id)
}

/// 列出待导入项：已存在（同名 / 同 key）的不会出现在结果里。
pub fn plan_import(
    home_dir: &Path,
    sessions_dir: &Path,
    app_id: AppId,
    groups: &[GroupId],
) -> Result<Vec<ImportPlanItem>, PlanError> {
    let meow_root = home_dir.join(".meowcode");
    let mut items: Vec<ImportPlanItem> = Vec::new();
    let wants = |group: GroupId| groups.contains(&group);

    if wants(GroupId::Mcp) {
        let source = source_mcp(home_dir, app_id);
        let current = read_meow_mcp(&meow_root)?;
        for (name, entry) in source {
            if js::truthy(js::get(&current, &name)) {
                continue;
            }
            items.push(ImportPlanItem {
                group: GroupId::Mcp.as_str(),
                name,
                key: None,
                source_path: None,
                target_name: None,
                index_line: None,
                entry: Some(entry),
            });
        }
    }

    if wants(GroupId::Memory) {
        let memory_dir = meow_root.join("memory");
        for candidate in memory_candidates(home_dir, app_id) {
            if exists(&memory_dir.join(&candidate.target_name)) {
                continue;
            }
            items.push(ImportPlanItem {
                group: GroupId::Memory.as_str(),
                name: candidate.target_name.clone(),
                key: None,
                source_path: Some(candidate.source_path),
                target_name: Some(candidate.target_name),
                index_line: Some(candidate.index_line),
                entry: None,
            });
        }
    }

    if wants(GroupId::Skills) {
        let skills_root = meow_root.join("skills");
        for dir in skill_source_dirs(home_dir, app_id) {
            let name = basename(&dir);
            if exists(&skills_root.join(&name)) {
                continue;
            }
            items.push(ImportPlanItem {
                group: GroupId::Skills.as_str(),
                name,
                key: None,
                source_path: Some(dir),
                target_name: None,
                index_line: None,
                entry: None,
            });
        }
    }

    if wants(GroupId::Tasks) {
        let imported = imported_task_keys(sessions_dir);
        let mut pending: Vec<(f64, ImportPlanItem)> = Vec::new();
        match app_id {
            AppId::Codex => {
                let (index, files) = parse_codex_sessions(&home_dir.join(".codex"));
                for file_path in files {
                    let Some(id) = codex_id_from_file_name(&file_path) else {
                        continue;
                    };
                    let key = format!("codex:{id}");
                    if imported.contains(&key) {
                        continue;
                    }
                    let meta = index
                        .iter()
                        .find(|(candidate, _)| *candidate == id)
                        .map(|(_, line)| line);
                    let title = match meta.and_then(|line| line.thread_name.as_ref()) {
                        None | Some(Value::Null) => {
                            format!("Codex session {}", js::slice(&id, 0, Some(8)))
                        }
                        Some(Value::String(text)) if !trim_js(text).is_empty() => {
                            trim_js(text).to_owned()
                        }
                        Some(_) => {
                            // `meta?.thread_name?.trim()` 在非字符串上抛 TypeError，
                            // Node 的 catch-all 会把它变成 400
                            return Err(PlanError {
                                message: "meta?.thread_name?.trim is not a function".to_owned(),
                            });
                        }
                    };
                    let created_at = match meta.and_then(|line| line.updated_at.as_ref()) {
                        Some(value) if js::truthy(Some(value)) => match value {
                            Value::String(text) => js::date_from_iso(text),
                            Value::Number(number) => {
                                js::date_from_number(number.as_f64().unwrap_or(f64::NAN))
                            }
                            Value::Bool(true) => js::date_from_number(1.0),
                            _ => f64::NAN,
                        },
                        _ => match std::fs::metadata(&file_path)
                            .ok()
                            .and_then(|metadata| mtime_ms(&metadata))
                        {
                            Some(millis) => js::date_from_number(millis),
                            None => now_ms(),
                        },
                    };
                    pending.push((
                        created_at,
                        ImportPlanItem {
                            group: GroupId::Tasks.as_str(),
                            name: title,
                            key: Some(key),
                            source_path: Some(file_path),
                            target_name: None,
                            index_line: None,
                            entry: None,
                        },
                    ));
                }
            }
            AppId::Qoder | AppId::QoderIntl => {
                for convo in qoder_conversation_metas(home_dir, app_id) {
                    if imported.contains(&convo.key) {
                        continue;
                    }
                    pending.push((
                        convo.created_at,
                        ImportPlanItem {
                            group: GroupId::Tasks.as_str(),
                            name: convo.title,
                            key: Some(convo.key),
                            source_path: None,
                            target_name: None,
                            index_line: None,
                            entry: None,
                        },
                    ));
                }
            }
            AppId::OpenCode => {
                for convo in opencode_conversation_metas(home_dir) {
                    if imported.contains(&convo.key) {
                        continue;
                    }
                    pending.push((
                        convo.created_at,
                        ImportPlanItem {
                            group: GroupId::Tasks.as_str(),
                            name: convo.title,
                            key: Some(convo.key),
                            source_path: None,
                            target_name: None,
                            index_line: None,
                            entry: None,
                        },
                    ));
                }
            }
            AppId::Zcode => {
                for convo in zcode_conversation_metas(home_dir) {
                    if imported.contains(&convo.key) {
                        continue;
                    }
                    pending.push((
                        convo.created_at,
                        ImportPlanItem {
                            group: GroupId::Tasks.as_str(),
                            name: convo.title,
                            key: Some(convo.key),
                            source_path: None,
                            target_name: None,
                            index_line: None,
                            entry: None,
                        },
                    ));
                }
            }
            AppId::Dsh => {
                for convo in dsh_conversations(home_dir) {
                    if imported.contains(&convo.key) {
                        continue;
                    }
                    pending.push((
                        convo.created_at,
                        ImportPlanItem {
                            group: GroupId::Tasks.as_str(),
                            name: convo.title,
                            key: Some(convo.key),
                            source_path: None,
                            target_name: None,
                            index_line: None,
                            entry: None,
                        },
                    ));
                }
            }
            AppId::WorkBuddy | AppId::WorkBuddyAi => {
                let files = workbuddy_conversation_files(home_dir, app_id);
                for convo in workbuddy_conversation_metas(home_dir, app_id, &files) {
                    if imported.contains(&convo.key) {
                        continue;
                    }
                    pending.push((
                        convo.created_at,
                        ImportPlanItem {
                            group: GroupId::Tasks.as_str(),
                            name: convo.title,
                            key: Some(convo.key),
                            source_path: None,
                            target_name: None,
                            index_line: None,
                            entry: None,
                        },
                    ));
                }
            }
        }
        // 最近的会话先导；单次上限防止一次灌进几百条
        pending.sort_by(|left, right| js::cmp_descending(left.0, right.0));
        items.extend(
            pending
                .into_iter()
                .take(MAX_TASK_SESSIONS_PER_APPLY)
                .map(|(_, item)| item),
        );
    }

    Ok(items)
}

// ---------------------------------------------------------------------------
// 测试
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_and_group_ids_round_trip_and_reject_anything_else() {
        for app in AppId::ALL {
            assert_eq!(AppId::parse(app.as_str()), Some(app));
        }
        assert_eq!(AppId::parse("Qoder"), None);
        assert_eq!(AppId::parse(""), None);
        for group in GroupId::ALL {
            assert_eq!(GroupId::parse(group.as_str()), Some(group));
        }
        assert_eq!(GroupId::parse("task"), None);
    }

    #[test]
    fn object_entries_put_array_index_keys_first_in_numeric_order() {
        let value: Value = serde_json::from_str(r#"{"b":1,"2":2,"a":3,"1":4,"01":5}"#).unwrap();
        let keys: Vec<String> = js::entries(&value)
            .into_iter()
            .map(|(key, _)| key)
            .collect();
        assert_eq!(keys, ["1", "2", "b", "a", "01"]);
    }

    #[test]
    fn split_lines_drops_exactly_one_carriage_return() {
        assert_eq!(js::split_lines("a\r\nb\n\rc"), ["a", "b", "\rc"]);
        assert_eq!(js::split_lines(""), [""]);
    }

    #[test]
    fn slice_counts_utf16_code_units() {
        assert_eq!(js::slice("abcdef", 0, Some(3)), "abc");
        assert_eq!(js::slice("abcdef", -2, None), "ef");
        assert_eq!(js::slice("abcdef", 2, Some(99)), "cdef");
        assert_eq!(js::slice("a😀b", 0, Some(2)), "a\u{FFFD}");
        assert_eq!(js::utf16_len("a😀b"), 4);
    }

    #[test]
    fn descending_sort_treats_nan_as_equal() {
        assert_eq!(js::cmp_descending(1.0, 2.0), Ordering::Greater);
        assert_eq!(js::cmp_descending(f64::NAN, 2.0), Ordering::Equal);
        assert_eq!(js::cmp_descending(2.0, 2.0), Ordering::Equal);
    }

    #[test]
    fn date_from_iso_matches_the_ecma_format() {
        assert_eq!(js::date_from_iso("1970-01-01T00:00:00.000Z"), 0.0);
        assert_eq!(
            js::date_from_iso("2026-10-06T03:08:22.591Z"),
            1_791_256_102_591.0
        );
        assert_eq!(
            js::date_from_iso("2026-10-06T03:08:22.591+01:00"),
            1_791_252_502_591.0
        );
        assert_eq!(js::date_from_iso("2026-10-06"), 1_791_244_800_000.0);
        // 本地时区那一支刻意不实现
        assert!(js::date_from_iso("2026-10-06T11:12:20").is_nan());
        assert!(js::date_from_iso("not-a-date").is_nan());
        assert!(js::date_from_iso("2026-02-30T00:00:00Z").is_nan());
        assert!(js::date_from_iso("2026-13-01").is_nan());
    }

    #[test]
    fn date_from_number_clips_like_time_clip() {
        assert_eq!(js::date_from_number(1.9), 1.0);
        assert!(js::date_from_number(f64::NAN).is_nan());
        assert!(js::date_from_number(9e15).is_nan());
    }

    #[test]
    fn jsonc_strips_comments_and_trailing_commas() {
        let raw = "{\n  // 注释\n  \"a\": 1, /* 块 */\n  \"b\": \"http://x\",\n}";
        assert_eq!(
            jsonc::parse(raw),
            Some(serde_json::json!({ "a": 1, "b": "http://x" }))
        );
        // 合法 JSON 直接过，不会走剥注释那一遍
        assert_eq!(
            jsonc::parse(r#"{"a": "x//y"}"#),
            Some(serde_json::json!({ "a": "x//y" }))
        );
        // 剥注释那一遍里，字符串里的 `//` 前面是 `x`（不是 `:` / `"` / `\`）→ 会被剥掉 → 解析失败
        assert_eq!(jsonc::parse(r#"{"a": "x//y",}"#), None);
        // 前面是 `:` 的 `//`（URL）不受影响
        assert_eq!(
            jsonc::parse("{\"a\": \"http://x\",}"),
            Some(serde_json::json!({ "a": "http://x" }))
        );
        assert_eq!(jsonc::parse("not json"), None);
    }

    #[test]
    fn basename_keeps_a_name_that_is_entirely_the_extension() {
        assert_eq!(basename_without(Path::new("/a/b/c.jsonl"), ".jsonl"), "c");
        assert_eq!(
            basename_without(Path::new("/a/b/.jsonl"), ".jsonl"),
            ".jsonl"
        );
        assert_eq!(
            basename_without(Path::new("/a/b/x.jsonl.jsonl"), ".jsonl"),
            "x.jsonl"
        );
    }

    #[test]
    fn replace_first_handles_dollar_patterns() {
        assert_eq!(js::replace_first("a(b)c(b)", "(b)", "(x)"), "a(x)c(b)");
        assert_eq!(js::replace_first("ab", "b", "$$"), "a$");
        assert_eq!(js::replace_first("ab", "b", "$&"), "ab");
        assert_eq!(js::replace_first("ab", "b", "$1"), "a$1");
    }

    #[test]
    fn user_queries_are_extracted_lazily() {
        let text = "<system-reminder>x</system-reminder>\n<user_query> 问题 </user_query>";
        assert_eq!(js::user_queries(text), [" 问题 "]);
        assert!(js::user_queries("no tags").is_empty());
    }

    #[test]
    fn zstd_first_frame_ignores_trailing_data() {
        let frame = zstd::stream::encode_all(&b"AAA\n"[..], 3).unwrap();
        let mut both = frame.clone();
        both.extend_from_slice(&zstd::stream::encode_all(&b"BBB\n"[..], 3).unwrap());
        assert_eq!(zstdframes::decompress_all_frames(&both), "AAA\nBBB\n");
        let mut with_garbage = frame.clone();
        with_garbage.extend_from_slice(b"not zstd at all");
        assert_eq!(zstdframes::decompress_all_frames(&with_garbage), "AAA\n");
        assert_eq!(zstdframes::decompress_all_frames(b"not zstd"), "");
        assert_eq!(zstdframes::decompress_all_frames(b""), "");
    }

    /// `importedTaskKeys` 的三条口径：首行坏掉、`type !== "session"`、`description` 不是字符串。
    /// 这几条没法走 HTTP 契约（Node 服务端启动时 restore 不了这种会话文件），用单测钉。
    #[test]
    fn imported_task_keys_only_takes_session_headers_with_string_descriptions() {
        let dir = std::env::temp_dir().join(format!("meow-import-keys-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let write = |name: &str, body: &str| std::fs::write(dir.join(name), body).unwrap();
        write(
            "ok.jsonl",
            "{\"type\":\"session\",\"description\":\"codex:a\"}\n",
        );
        write("no-description.jsonl", "{\"type\":\"session\"}\n");
        write("bad-first-line.jsonl", "not json at all\nsecond line\n");
        write(
            "wrong-type.jsonl",
            "{\"type\":\"other\",\"description\":\"codex:b\"}\n",
        );
        write(
            "null-description.jsonl",
            "{\"type\":\"session\",\"description\":null}\n",
        );
        write(
            "numeric-description.jsonl",
            "{\"type\":\"session\",\"description\":7}\n",
        );
        write("null-header.jsonl", "null\n");
        write(
            "notes.txt",
            "{\"type\":\"session\",\"description\":\"codex:c\"}\n",
        );

        let mut keys: Vec<String> = imported_task_keys(&dir).into_iter().collect();
        keys.sort();
        assert_eq!(keys, ["codex:a"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `importedTaskKeys` 只读文件头 4096 字节：首行超长时 `JSON.parse` 必然失败 → 跳过。
    #[test]
    fn imported_task_keys_only_reads_the_first_4096_bytes() {
        let dir =
            std::env::temp_dir().join(format!("meow-import-keys-long-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let padding = "x".repeat(SESSION_HEADER_BYTES);
        std::fs::write(
            dir.join("long.jsonl"),
            format!("{{\"type\":\"session\",\"pad\":\"{padding}\",\"description\":\"codex:a\"}}\n"),
        )
        .unwrap();
        assert!(imported_task_keys(&dir).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
