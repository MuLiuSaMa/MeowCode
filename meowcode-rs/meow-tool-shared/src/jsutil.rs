//! 与 JavaScript 语义对齐的小工具（`String(x)` / `Number(x)` / 默认 `.sort()`）。
//!
//! `meow-store::js` 与 `meow-context::js` 已经钉死了 UTF-16 长度、`\s` 字符集、
//! `trim` 与 `Number.prototype.toString`，这里只补它们没有覆盖、而工具层共享件要用的
//! 三个：`String(value)`（`tool_search` 的 `String(args.query ?? "")` 与
//! `executeTool` 的 `String(error)`）、`Number(value)`（`limit` 的 `Number(args.limit) || 5`
//! —— 数组走 ToPrimitive，`Number([7]) === 7`、`Number([]) === 0`）、以及
//! `Array.prototype.sort()` 的默认比较（UTF-16 码元序，**不是** `localeCompare`）。

use serde_json::Value;

/// `String(value)`；`None` 代表 `undefined`。
pub fn js_string_of(value: Option<&Value>) -> String {
    match value {
        None => "undefined".to_owned(),
        Some(Value::Null) => "null".to_owned(),
        Some(Value::Bool(true)) => "true".to_owned(),
        Some(Value::Bool(false)) => "false".to_owned(),
        Some(Value::Number(number)) => {
            meow_context::js::number_to_string(number.as_f64().unwrap_or(f64::NAN))
        }
        Some(Value::String(text)) => text.clone(),
        // `Array.prototype.join`：`null` / `undefined` 元素落成空串。
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| match item {
                Value::Null => String::new(),
                other => js_string_of(Some(other)),
            })
            .collect::<Vec<_>>()
            .join(","),
        // 普通对象没有自定义 `toString`，一律是这串字面量。
        Some(Value::Object(_)) => "[object Object]".to_owned(),
    }
}

/// `Number(value)`；`None` 代表 `undefined`（NaN）。
pub fn js_number_of(value: Option<&Value>) -> f64 {
    match value {
        None => f64::NAN,
        // 数组走 ToPrimitive → `join(",")` 再 StringToNumber：委托给已契约化的字符串实现。
        Some(Value::Array(_)) => meow_context::js::to_number(&Value::String(js_string_of(value))),
        // 对象 → "[object Object]" → NaN。
        Some(Value::Object(_)) => f64::NAN,
        Some(other) => meow_context::js::to_number(other),
    }
}

/// `Array.prototype.sort()` 的默认比较：逐 UTF-16 码元比，**不是** ICU 序。
pub fn js_default_cmp(left: &str, right: &str) -> std::cmp::Ordering {
    left.encode_utf16().cmp(right.encode_utf16())
}

/// `text.replace(/\s+/g, " ")`：JS 的 `\s` 连续段折成一个 U+0020。
pub fn collapse_js_whitespace(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_run = false;
    for c in text.chars() {
        if meow_store::js::is_js_space(c) {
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

/// `text.trimEnd()`（JS 的空白集，比 Rust 的 `trim_end` 多 U+FEFF、少 U+0085）。
pub fn trim_end_js(text: &str) -> &str {
    text.trim_end_matches(meow_store::js::is_js_space)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn string_conversion_matches_javascript() {
        assert_eq!(js_string_of(None), "undefined");
        assert_eq!(js_string_of(Some(&Value::Null)), "null");
        assert_eq!(js_string_of(Some(&json!(false))), "false");
        assert_eq!(js_string_of(Some(&json!(42))), "42");
        assert_eq!(js_string_of(Some(&json!(30.5))), "30.5");
        assert_eq!(js_string_of(Some(&json!("raw"))), "raw");
        assert_eq!(js_string_of(Some(&json!([1, null, 2]))), "1,,2");
        assert_eq!(js_string_of(Some(&json!({ "a": 1 }))), "[object Object]");
    }

    #[test]
    fn number_conversion_matches_javascript() {
        assert!(js_number_of(None).is_nan());
        assert_eq!(js_number_of(Some(&Value::Null)), 0.0);
        assert_eq!(js_number_of(Some(&json!(true))), 1.0);
        assert_eq!(js_number_of(Some(&json!("3"))), 3.0);
        assert!(js_number_of(Some(&json!("abc"))).is_nan());
        assert_eq!(js_number_of(Some(&json!(""))), 0.0);
        assert_eq!(js_number_of(Some(&json!([]))), 0.0);
        assert_eq!(js_number_of(Some(&json!([7]))), 7.0);
        assert!(js_number_of(Some(&json!([1, 2]))).is_nan());
        assert!(js_number_of(Some(&json!({}))).is_nan());
    }

    #[test]
    fn default_sort_is_utf16_code_unit_order() {
        let mut names = vec!["tool_tool", "tool tool", "tool-tool", "TOOL", "tool"];
        names.sort_by(|a, b| js_default_cmp(a, b));
        assert_eq!(
            names,
            vec!["TOOL", "tool", "tool tool", "tool-tool", "tool_tool"]
        );
    }

    #[test]
    fn whitespace_runs_collapse_to_one_space() {
        assert_eq!(collapse_js_whitespace("a \t\n b\u{00a0}c"), "a b c");
        assert_eq!(collapse_js_whitespace("   "), " ");
        assert_eq!(trim_end_js("x  \u{feff}"), "x");
    }
}
