//! 插件 hook 的合并语义（对齐 `src/plugins/hooks.ts` 的 `runHook`）。
//!
//! 这个文件是纯逻辑：handler 由调用方注入（Node 侧对应 `PluginRegistry.getHookHandlers`），
//! 这里只负责「按注册顺序串行执行 + 合并结果」的四条规则：
//!
//! - **transform 链式**：改写字段的同时**回写 event**，后注册的 handler 看到前者改过的值；
//!   改写结果累积进返回值（`merged` 的键序即写入顺序）。
//! - **block 短路**：任一 handler 返回 `block: true` 立即返回；`permission_request` 的形状是
//!   `{ permission: "deny" }`，其余是 `{ block: true }`；`reason` 只在是 string 时带。
//! - **permission 折叠**：deny 立即短路（`tool_call` 的 deny 转成 block）；ask 覆盖非 ask 并在
//!   `reason` 尚未是 string 时写入；allow 只在未设置时写入。
//! - **失败降级**：handler 抛错 / 超时视为「本次无结果」，记一次 handler 错误后继续下一个。
//!
//! 与 Node 的对齐点：`typeof result === "object"` 把**数组**也算对象（数组照常进入合并，只是
//! 取不到字段）；`!result` 与原始值直接跳过；`merged` 为空时返回 `None`（Node 的 `undefined`）。
//!
//! 超时在 Node 里由 `withTimeout` 套 Promise 实现；Rust 侧把「超时」显式建模成
//! [`HandlerOutcome::Timeout`]，由调用方的执行器（未来的回合循环）在超时后返回它，
//! 合并语义不变。

use serde_json::{Map, Value};

use meow_store::js::trim_js;

/// 单个 handler 的默认超时（`DEFAULT_HOOK_TIMEOUT_MS`）。
pub const DEFAULT_HOOK_TIMEOUT_MS: f64 = 5_000.0;

/// `PluginHookName`：22 个事件名。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookName {
    ToolCall,
    ToolResult,
    PromptSubmit,
    PermissionRequest,
    TurnStart,
    TurnStop,
    TurnEnd,
    SessionStart,
    SessionEnd,
    SessionInfoChanged,
    ModelSwitch,
    SubagentStart,
    SubagentStop,
    CompactionStart,
    CompactionEnd,
    Interrupt,
    ToolExecutionStart,
    ToolExecutionEnd,
    AssistantMessageStart,
    AssistantMessageEnd,
    ContextInject,
    BeforeProviderRequest,
}

impl HookName {
    pub const ALL: [HookName; 22] = [
        HookName::ToolCall,
        HookName::ToolResult,
        HookName::PromptSubmit,
        HookName::PermissionRequest,
        HookName::TurnStart,
        HookName::TurnStop,
        HookName::TurnEnd,
        HookName::SessionStart,
        HookName::SessionEnd,
        HookName::SessionInfoChanged,
        HookName::ModelSwitch,
        HookName::SubagentStart,
        HookName::SubagentStop,
        HookName::CompactionStart,
        HookName::CompactionEnd,
        HookName::Interrupt,
        HookName::ToolExecutionStart,
        HookName::ToolExecutionEnd,
        HookName::AssistantMessageStart,
        HookName::AssistantMessageEnd,
        HookName::ContextInject,
        HookName::BeforeProviderRequest,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            HookName::ToolCall => "tool_call",
            HookName::ToolResult => "tool_result",
            HookName::PromptSubmit => "prompt_submit",
            HookName::PermissionRequest => "permission_request",
            HookName::TurnStart => "turn_start",
            HookName::TurnStop => "turn_stop",
            HookName::TurnEnd => "turn_end",
            HookName::SessionStart => "session_start",
            HookName::SessionEnd => "session_end",
            HookName::SessionInfoChanged => "session_info_changed",
            HookName::ModelSwitch => "model_switch",
            HookName::SubagentStart => "subagent_start",
            HookName::SubagentStop => "subagent_stop",
            HookName::CompactionStart => "compaction_start",
            HookName::CompactionEnd => "compaction_end",
            HookName::Interrupt => "interrupt",
            HookName::ToolExecutionStart => "tool_execution_start",
            HookName::ToolExecutionEnd => "tool_execution_end",
            HookName::AssistantMessageStart => "assistant_message_start",
            HookName::AssistantMessageEnd => "assistant_message_end",
            HookName::ContextInject => "context_inject",
            HookName::BeforeProviderRequest => "before_provider_request",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|hook| hook.as_str() == name)
    }
}

/// handler 的三种结局。Node 里是「返回值 / 抛错 / 超时」，这里显式化。
#[derive(Debug, Clone, PartialEq)]
pub enum HandlerOutcome {
    /// 返回值（可能是任意 JSON：对象、数组、原始值、null）。
    Value(Value),
    /// handler 抛错；携带 `error.message`。
    Error(String),
    /// 超时（Node 的 `HookTimeoutError`）。
    Timeout,
}

pub trait HookHandler {
    fn handle(&self, event: &mut Value, context: Option<&Value>) -> HandlerOutcome;
}

impl<F> HookHandler for F
where
    F: Fn(&mut Value, Option<&Value>) -> HandlerOutcome + ?Sized,
{
    fn handle(&self, event: &mut Value, context: Option<&Value>) -> HandlerOutcome {
        self(event, context)
    }
}

/// 一个注册项：`registry.getHookHandlers(name)` 的元素。
pub struct HookRegistration<'a> {
    pub plugin_id: &'a str,
    pub handler: &'a dyn HookHandler,
}

/// `registry.reportHandlerError(pluginId, hook, error)` 的记录。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookHandlerError {
    pub plugin_id: String,
    pub hook: &'static str,
    pub message: String,
}

/// `hookTimeoutMs()`：`Number(MEOWCODE_HOOK_TIMEOUT_MS)`，非有限或 ≤0 回落默认值。
pub fn hook_timeout_ms(raw: Option<&str>) -> f64 {
    let number = raw.map(js_number).unwrap_or(f64::NAN);
    if number.is_finite() && number > 0.0 {
        number
    } else {
        DEFAULT_HOOK_TIMEOUT_MS
    }
}

/// 串行执行 handler 并合并结果。`event` 会被 transform 链原地改写（与 Node 一致）。
///
/// `errors` 追加每个失败 handler 的一条记录；返回值是 `merged`（空则 `None`）。
pub fn run_hook(
    name: HookName,
    handlers: &[HookRegistration<'_>],
    event: &mut Value,
    context: Option<&Value>,
    timeout_ms: f64,
    errors: &mut Vec<HookHandlerError>,
) -> Option<Value> {
    if handlers.is_empty() {
        return None;
    }
    let mut merged = Map::new();

    for registration in handlers {
        let result = match registration.handler.handle(event, context) {
            HandlerOutcome::Value(value) => value,
            HandlerOutcome::Error(message) => {
                errors.push(HookHandlerError {
                    plugin_id: registration.plugin_id.to_owned(),
                    hook: name.as_str(),
                    message,
                });
                continue;
            }
            HandlerOutcome::Timeout => {
                errors.push(HookHandlerError {
                    plugin_id: registration.plugin_id.to_owned(),
                    hook: name.as_str(),
                    message: format!(
                        "hook timed out after {}ms; treated as no result",
                        js_number_to_string(timeout_ms)
                    ),
                });
                continue;
            }
        };
        // `!result || typeof result !== "object"`：null / 原始值跳过；数组算对象，照常进入合并
        if !matches!(result, Value::Object(_) | Value::Array(_)) {
            continue;
        }

        if field(&result, "block") == Some(&Value::Bool(true)) {
            let mut out = Map::new();
            if name == HookName::PermissionRequest {
                out.insert("permission".to_owned(), Value::String("deny".to_owned()));
            } else {
                out.insert("block".to_owned(), Value::Bool(true));
            }
            if let Some(reason) = field(&result, "reason").and_then(Value::as_str) {
                out.insert("reason".to_owned(), Value::String(reason.to_owned()));
            }
            return Some(Value::Object(out));
        }

        let permission = field(&result, "permission").and_then(Value::as_str);
        if name == HookName::ToolCall && permission == Some("deny") {
            return Some(block_with_reason(&result));
        }
        if name == HookName::PermissionRequest && permission == Some("deny") {
            let mut out = Map::new();
            out.insert("permission".to_owned(), Value::String("deny".to_owned()));
            if let Some(reason) = field(&result, "reason").and_then(Value::as_str) {
                out.insert("reason".to_owned(), Value::String(reason.to_owned()));
            }
            return Some(Value::Object(out));
        }

        if matches!(name, HookName::ToolCall | HookName::PermissionRequest)
            && matches!(permission, Some("allow") | Some("ask"))
        {
            let current = merged.get("permission").and_then(Value::as_str);
            if permission == Some("ask") && current != Some("ask") {
                merged.insert("permission".to_owned(), Value::String("ask".to_owned()));
                if let Some(reason) = field(&result, "reason").and_then(Value::as_str)
                    && !merged.get("reason").is_some_and(Value::is_string)
                {
                    merged.insert("reason".to_owned(), Value::String(reason.to_owned()));
                }
            } else if permission == Some("allow") && current.is_none() {
                merged.insert("permission".to_owned(), Value::String("allow".to_owned()));
            }
        }

        match name {
            HookName::ToolCall => {
                if let Some(input) = field(&result, "input").filter(|value| is_object(value)) {
                    let input = input.clone();
                    set_event_field(event, "input", input.clone());
                    merged.insert("input".to_owned(), input);
                }
            }
            HookName::ToolResult => {
                if let Some(output) = field(&result, "output").and_then(Value::as_str) {
                    let output = output.to_owned();
                    set_event_field(event, "output", Value::String(output.clone()));
                    merged.insert("output".to_owned(), Value::String(output));
                }
                if let Some(ok) = field(&result, "ok").and_then(Value::as_bool) {
                    set_event_field(event, "ok", Value::Bool(ok));
                    merged.insert("ok".to_owned(), Value::Bool(ok));
                }
            }
            HookName::PromptSubmit => {
                if let Some(text) = field(&result, "text").and_then(Value::as_str) {
                    let text = text.to_owned();
                    set_event_field(event, "text", Value::String(text.clone()));
                    merged.insert("text".to_owned(), Value::String(text));
                }
            }
            HookName::ContextInject => {
                let notes: Vec<Value> = match field(&result, "notes") {
                    Some(Value::Array(items)) => items
                        .iter()
                        .filter(|note| note.as_str().is_some_and(|text| !trim_js(text).is_empty()))
                        .cloned()
                        .collect(),
                    _ => Vec::new(),
                };
                if !notes.is_empty() {
                    let mut all = match merged.get("notes") {
                        Some(Value::Array(existing)) => existing.clone(),
                        _ => Vec::new(),
                    };
                    all.extend(notes);
                    merged.insert("notes".to_owned(), Value::Array(all));
                }
            }
            HookName::BeforeProviderRequest => {
                if let Some(messages) = field(&result, "messages").and_then(Value::as_array) {
                    let messages = Value::Array(messages.clone());
                    set_event_field(event, "messages", messages.clone());
                    merged.insert("messages".to_owned(), messages);
                }
                if let Some(tools) = field(&result, "tools").and_then(Value::as_array) {
                    merged.insert("tools".to_owned(), Value::Array(tools.clone()));
                }
                // `{ ...旧, ...新 }`：旧键在前、重名键保留原位置但取新值。
                // 数组也会被展开成对象（`{ ...[1] }` → `{ "0": 1 }`）——`typeof [] === "object"`。
                if let Some(extra) = field(&result, "extraBody").filter(|value| is_object(value)) {
                    let mut next = Map::new();
                    if let Some(Value::Object(existing)) = merged.get("extraBody") {
                        for (key, value) in existing {
                            next.insert(key.clone(), value.clone());
                        }
                    }
                    match extra {
                        Value::Object(incoming) => {
                            for (key, value) in incoming {
                                next.insert(key.clone(), value.clone());
                            }
                        }
                        Value::Array(items) => {
                            for (index, value) in items.iter().enumerate() {
                                next.insert(index.to_string(), value.clone());
                            }
                        }
                        _ => {}
                    }
                    merged.insert("extraBody".to_owned(), Value::Object(next));
                }
            }
            _ => {}
        }
    }

    if merged.is_empty() {
        None
    } else {
        Some(Value::Object(merged))
    }
}

fn field<'a>(result: &'a Value, key: &str) -> Option<&'a Value> {
    result.as_object().and_then(|map| map.get(key))
}

fn is_object(value: &Value) -> bool {
    matches!(value, Value::Object(_) | Value::Array(_))
}

fn block_with_reason(result: &Value) -> Value {
    let mut out = Map::new();
    out.insert("block".to_owned(), Value::Bool(true));
    if let Some(reason) = field(result, "reason").and_then(Value::as_str) {
        out.insert("reason".to_owned(), Value::String(reason.to_owned()));
    }
    Value::Object(out)
}

fn set_event_field(event: &mut Value, key: &str, value: Value) {
    if let Value::Object(map) = event {
        map.insert(key.to_owned(), value);
    }
}

/// `Number(text)` 的常用子集：空串 0、十六进制/二进制/八进制前缀、`Infinity`、十进制与指数；
/// 其余一律 NaN（Node 对 `"abc"` 给 NaN，对 `"0x10"` 给 16）。
fn js_number(text: &str) -> f64 {
    let trimmed = trim_js(text);
    if trimmed.is_empty() {
        return 0.0;
    }
    let (sign, body) = match trimmed.as_bytes().first() {
        Some(b'+') => (1.0, &trimmed[1..]),
        Some(b'-') => (-1.0, &trimmed[1..]),
        _ => (1.0, trimmed),
    };
    if body == "Infinity" {
        return sign * f64::INFINITY;
    }
    for (prefix, radix) in [("0x", 16u32), ("0b", 2), ("0o", 8)] {
        if let Some(rest) = body
            .strip_prefix(prefix)
            .or_else(|| body.strip_prefix(&prefix.to_uppercase()))
        {
            return u128::from_str_radix(rest, radix)
                .map(|value| sign * value as f64)
                .unwrap_or(f64::NAN);
        }
    }
    // 十进制文法：数字 / 小数点 / 指数，其余字符一律 NaN
    if !body
        .bytes()
        .all(|byte| byte.is_ascii_digit() || matches!(byte, b'.' | b'e' | b'E' | b'+' | b'-'))
    {
        return f64::NAN;
    }
    trimmed.parse::<f64>().unwrap_or(f64::NAN)
}

/// 模板串里的 `${number}`：`"5000"`、`"1500.5"`、`"1e+21"`、`"NaN"`。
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
    let magnitude = value.abs();
    if value.fract() == 0.0 && magnitude < 1e21 {
        return format!("{value:.0}");
    }
    if magnitude >= 1e21 || magnitude < 1e-6 {
        let exponent = format!("{value:e}");
        return match exponent.split_once('e') {
            Some((mantissa, power)) => {
                let power: i32 = power.parse().unwrap_or(0);
                format!(
                    "{mantissa}e{}{}",
                    if power < 0 { "-" } else { "+" },
                    power.abs()
                )
            }
            None => exponent,
        };
    }
    format!("{value}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hook_names_round_trip() {
        assert_eq!(HookName::ALL.len(), 22);
        for hook in HookName::ALL {
            assert_eq!(HookName::parse(hook.as_str()), Some(hook));
        }
        assert_eq!(HookName::parse("nope"), None);
    }

    #[test]
    fn timeout_follows_number_semantics() {
        assert_eq!(hook_timeout_ms(None), DEFAULT_HOOK_TIMEOUT_MS);
        assert_eq!(hook_timeout_ms(Some("")), DEFAULT_HOOK_TIMEOUT_MS);
        assert_eq!(hook_timeout_ms(Some("abc")), DEFAULT_HOOK_TIMEOUT_MS);
        assert_eq!(hook_timeout_ms(Some("0")), DEFAULT_HOOK_TIMEOUT_MS);
        assert_eq!(hook_timeout_ms(Some("-5")), DEFAULT_HOOK_TIMEOUT_MS);
        assert_eq!(hook_timeout_ms(Some(" 250 ")), 250.0);
        assert_eq!(hook_timeout_ms(Some("1e3")), 1_000.0);
        assert_eq!(hook_timeout_ms(Some("0x10")), 16.0);
        assert_eq!(hook_timeout_ms(Some("Infinity")), DEFAULT_HOOK_TIMEOUT_MS);
    }

    #[test]
    fn timeout_message_uses_template_number_formatting() {
        assert_eq!(js_number_to_string(5_000.0), "5000");
        assert_eq!(js_number_to_string(1_500.5), "1500.5");
        assert_eq!(js_number_to_string(-0.0), "0");
        assert_eq!(js_number_to_string(1e21), "1e+21");
        assert_eq!(js_number_to_string(f64::NAN), "NaN");
        assert_eq!(js_number_to_string(f64::INFINITY), "Infinity");
    }
}
