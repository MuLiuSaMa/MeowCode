//! token 估算（↔ `src/agent/context.ts` 的估算部分）。
//!
//! 口径是「宁可高估（多裁）不可低估（溢出）」，所有数值都会进「是否压缩」
//! 「promptCacheKey 是否丢弃」「max_tokens 钳制」的判定，所以这里一律用 f64 复刻
//! JS 的 `Number` 语义：除法不提前取整、`Math.ceil` / `Math.max` 的 NaN 行为照抄。

use std::fmt;

use serde_json::Value;

use crate::js;
use crate::shape::{non_empty_array, role, string_field};

/// 非 CJK 文本的字符/token 比。
pub const DEFAULT_CHARS_PER_TOKEN: f64 = 4.0;
/// 结构化载荷（JSON / 工具参数）的字符/token 比：引号冒号括号都是独立 token。
pub const JSON_CHARS_PER_TOKEN: f64 = 3.0;
/// 每条消息的 role / 包裹开销（Anthropic 口径约 4 token/条）。
pub const MESSAGE_OVERHEAD_TOKENS: f64 = 4.0;
/// 单张图片的 token 估算（主流 1280–1568px 截图口径）。
pub const IMAGE_TOKEN_ESTIMATE: f64 = 1_500.0;
/// 单个文档块的下限；页数可用时按页数取上限，否则按体积回退。
pub const DOCUMENT_TOKEN_ESTIMATE: f64 = 4_000.0;
pub const DOCUMENT_TOKENS_PER_PAGE: f64 = 3_000.0;
/// 无页数回退：每 1MB base64 按 100k token 计。
pub const DOCUMENT_FALLBACK_TOKENS_PER_BASE64_MB: f64 = 100_000.0;

/// CJK 区间：与原先的正则字符类逐字一致（闭区间）。
fn is_cjk_unit(unit: u16) -> bool {
    matches!(
        unit,
        0x1100..=0x11ff
            | 0x3000..=0x30ff
            | 0x3400..=0x4dbf
            | 0x4e00..=0x9fff
            | 0xac00..=0xd7af
            | 0xf900..=0xfaff
            | 0xff00..=0xffef
    )
}

/// 粗略的 token 估算：CJK 按 1 字 ≈ 1 token，其余按 `charsPerToken` 折算。
///
/// 逐码元比较而不是正则匹配：50 万汉字的长会话里每轮要跑 6–10 次全历史扫描，
/// 临时数组是 GC 抖动的主要来源。`charsPerToken` 只作用于非 CJK 部分。
pub fn estimate_tokens(text: &str, chars_per_token: Option<f64>) -> f64 {
    // Node 的 `if (!text) return 0`：字符串里只有空串是 falsy。
    if text.is_empty() {
        return 0.0;
    }
    let ratio = chars_per_token.unwrap_or(DEFAULT_CHARS_PER_TOKEN);
    let mut cjk = 0.0f64;
    for unit in text.encode_utf16() {
        if is_cjk_unit(unit) {
            cjk += 1.0;
        }
    }
    let length = js::utf16_len(text) as f64;
    cjk + ((length - cjk) / ratio).ceil()
}

/// 结构化载荷的估算：同样的字符数按更密的 token 比折算。
///
/// 字符串入参按「已经是 JSON 文本」处理，不再二次序列化（否则工具参数会被算两遍转义）。
pub fn estimate_json_tokens(value: &Value) -> f64 {
    match value {
        // null / undefined 没有 JSON 文本，直接 0。
        Value::Null => 0.0,
        Value::String(text) => {
            if text.is_empty() {
                0.0
            } else {
                estimate_tokens(text, Some(JSON_CHARS_PER_TOKEN))
            }
        }
        other => {
            let text = js::stringify(other);
            if text.is_empty() {
                0.0
            } else {
                estimate_tokens(&text, Some(JSON_CHARS_PER_TOKEN))
            }
        }
    }
}

/// 单个文档块的估算：有页数按页数取上限，没有页数才退回保守的体积估算。
pub fn estimate_document_tokens(document: &Value) -> f64 {
    if let Some(pages) = document.get("pages") {
        // `document.pages && document.pages > 0`：`0` / `null` / `""` 都走体积回退。
        if js::truthy(pages) {
            let pages = js::to_number(pages);
            if pages > 0.0 {
                return js::max(
                    DOCUMENT_TOKEN_ESTIMATE,
                    pages.ceil() * DOCUMENT_TOKENS_PER_PAGE,
                );
            }
        }
    }
    // 体积回退必须写成 (len / 1e6) * 1e5：换一种结合顺序，浮点舍入就可能差 1。
    let data_len = string_field(document, "data")
        .map(js::utf16_len)
        .unwrap_or(0) as f64;
    js::max(
        DOCUMENT_TOKEN_ESTIMATE,
        ((data_len / 1_000_000.0) * DOCUMENT_FALLBACK_TOKENS_PER_BASE64_MB).ceil(),
    )
}

/// 当前 user 回合本身已经放不进模型窗口：压缩旧历史也救不了，必须在发请求前拒绝。
#[derive(Debug, Clone, PartialEq)]
pub struct PromptTooLargeError {
    pub input_tokens: f64,
    pub output_tokens: f64,
    pub context_window: f64,
}

impl PromptTooLargeError {
    pub fn new(input_tokens: f64, output_tokens: f64, context_window: f64) -> Self {
        Self {
            input_tokens,
            output_tokens,
            context_window,
        }
    }

    /// Node 的 `error.name`。
    pub fn name(&self) -> &'static str {
        "PromptTooLargeError"
    }

    /// Node 的 `error.message`（数字走 `toLocaleString`，与 UI 文案逐字一致）。
    pub fn message(&self) -> String {
        format!(
            "当前消息/附件约 {} tokens，超过模型窗口 {}（已预留输出 {}）。请拆分 PDF、减少附件，或改用文件工具分页读取。",
            js::to_locale_string(self.input_tokens),
            js::to_locale_string(self.context_window),
            js::to_locale_string(self.output_tokens),
        )
    }
}

impl fmt::Display for PromptTooLargeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message())
    }
}

impl std::error::Error for PromptTooLargeError {}

/// 单条消息的估算（role / 包裹开销 + 正文 + 工具调用 + 图片 + 文档 + thinking 块）。
pub fn estimate_message_tokens(message: &Value) -> f64 {
    // 每条消息的 role / 包裹开销：不加会让长会话的估算随条数线性偏低。
    let mut total = MESSAGE_OVERHEAD_TOKENS;
    total += estimate_tokens(string_field(message, "content").unwrap_or(""), None);

    // 服务端原生压缩的加密 item：base64 密文按 JSON 口径折算，
    // 它是后续每次请求都要回放的固定开销。
    if role(message) == Some("native_compaction") {
        let items = message
            .get("native")
            .and_then(|native| native.get("items"))
            .unwrap_or(&Value::Null);
        total += estimate_json_tokens(items);
    }

    if let Some(calls) = non_empty_array(message, "tool_calls") {
        for call in calls {
            let function = call.get("function");
            total += estimate_tokens(
                function.and_then(|f| string_field(f, "name")).unwrap_or(""),
                None,
            );
            // 参数是模型生成的 JSON（命令、diff、文件内容），按 JSON 口径而非文本口径。
            total += estimate_json_tokens(
                function
                    .and_then(|f| f.get("arguments"))
                    .unwrap_or(&Value::Null),
            );
        }
    }

    // 图片按张数计——按 base64 长度算会高估一个数量级。
    if let Some(images) = non_empty_array(message, "images") {
        total += images.len() as f64 * IMAGE_TOKEN_ESTIMATE;
    }

    if let Some(documents) = non_empty_array(message, "documents") {
        for document in documents {
            total += estimate_document_tokens(document);
        }
    }

    // thinking 块会随请求回传，必须计入；reasoning 只是本地存档，不计。
    if let Some(blocks) = non_empty_array(message, "anthropic_thinking") {
        for block in blocks {
            if string_field(block, "type") == Some("thinking") {
                total += estimate_tokens(string_field(block, "thinking").unwrap_or(""), None);
                total += estimate_tokens(string_field(block, "signature").unwrap_or(""), None);
            } else {
                total += estimate_tokens(string_field(block, "data").unwrap_or(""), None);
            }
        }
    }

    total
}

/// 一组消息的估算 token 总量（上下文占用统计用）。
pub fn estimate_messages_tokens(messages: &[Value]) -> f64 {
    messages
        .iter()
        .fold(0.0, |sum, message| sum + estimate_message_tokens(message))
}

/// 工具定义的估算 token：schema 里全是引号、冒号、括号，按 JSON 口径折算。
///
/// Node 侧有一份「同一引用只算一次」的单槽缓存；Rust 的 `&Value` 是不可变借用，
/// 同一个输入算两次结果必然相同，缓存只在 Node 里是性能优化，不影响返回值，
/// 因此这里不搬（Node 那份缓存反而会在调用方原地改数组时给出过期值）。
pub fn estimate_tool_definitions_tokens(tools: &Value) -> f64 {
    if !js::truthy(tools) {
        return 0.0;
    }
    // `Array.isArray(tools) && tools.length === 0`：空数组没有 schema，直接 0。
    if matches!(tools, Value::Array(items) if items.is_empty()) {
        return 0.0;
    }
    estimate_json_tokens(tools)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn cjk_counts_one_token_per_character() {
        assert_eq!(estimate_tokens("你好世界", None), 4.0);
        assert_eq!(estimate_tokens("abcd", None), 1.0);
        assert_eq!(estimate_tokens("abcde", None), 2.0);
        assert_eq!(estimate_tokens("", None), 0.0);
        // 代理对占 2 个码元，两个码元都不在 CJK 区间里。
        assert_eq!(estimate_tokens("😀", None), 1.0);
        assert_eq!(estimate_tokens("你好abcde", Some(2.5)), 4.0);
    }

    #[test]
    fn zero_ratio_reproduces_javascript_non_finite() {
        assert!(estimate_tokens("abcde", Some(0.0)).is_infinite());
        assert!(estimate_tokens("你好", Some(0.0)).is_nan());
    }

    #[test]
    fn json_tokens_use_the_denser_ratio() {
        assert_eq!(estimate_json_tokens(&Value::Null), 0.0);
        assert_eq!(estimate_json_tokens(&json!("")), 0.0);
        assert_eq!(estimate_json_tokens(&json!("abc")), 1.0);
        assert_eq!(estimate_json_tokens(&json!({"a":1})), 3.0);
    }

    #[test]
    fn document_tokens_prefer_pages() {
        assert_eq!(
            estimate_document_tokens(&json!({"data":"x","pages":1})),
            4000.0
        );
        assert_eq!(
            estimate_document_tokens(&json!({"data":"x","pages":2})),
            6000.0
        );
        assert_eq!(
            estimate_document_tokens(&json!({"data":"x","pages":1.5})),
            6000.0
        );
        assert_eq!(estimate_document_tokens(&json!({"data":""})), 4000.0);
        // 40001 字符：浮点乘完是 4000.1000000000004，ceil 之后是 4001。
        let data = "x".repeat(40_001);
        assert_eq!(estimate_document_tokens(&json!({ "data": data })), 4001.0);
    }

    #[test]
    fn message_tokens_add_the_fixed_overhead() {
        assert_eq!(estimate_message_tokens(&json!({})), 4.0);
        assert_eq!(
            estimate_message_tokens(&json!({"role":"user","content":""})),
            4.0
        );
        assert_eq!(
            estimate_message_tokens(&json!({"role":"user","content":"hi","images":[{"data":"a"}]})),
            4.0 + 1.0 + 1500.0
        );
    }

    #[test]
    fn tool_definitions_short_circuit_empty_and_falsy() {
        assert_eq!(estimate_tool_definitions_tokens(&Value::Null), 0.0);
        assert_eq!(estimate_tool_definitions_tokens(&json!([])), 0.0);
        assert_eq!(estimate_tool_definitions_tokens(&json!(0)), 0.0);
        assert_eq!(estimate_tool_definitions_tokens(&json!("")), 0.0);
        assert_eq!(estimate_tool_definitions_tokens(&json!("abc")), 1.0);
    }

    #[test]
    fn prompt_too_large_message_matches_the_ui_copy() {
        let error = PromptTooLargeError::new(250_000.0, 8_192.0, 200_000.0);
        assert_eq!(
            error.message(),
            "当前消息/附件约 250,000 tokens，超过模型窗口 200,000（已预留输出 8,192）。\
             请拆分 PDF、减少附件，或改用文件工具分页读取。"
        );
        assert_eq!(error.name(), "PromptTooLargeError");
    }
}
