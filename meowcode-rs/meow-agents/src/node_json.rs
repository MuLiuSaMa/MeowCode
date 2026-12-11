//! `JSON.parse` 的宽松等价物。
//!
//! 差异只有一处：字面量溢出 `f64` 时（`1e400` / `-1e400`）Node 得到 `±Infinity` 并继续解析，
//! serde_json 则对整篇文档报 `number out of range`。`readSubagentLimitsFromEnv` 靠
//! `Number.isFinite` 把这类值丢掉，所以两边在「整篇只有溢出数字」时结果相同（都是 `{}`），
//! 但 `{"standard":1e400,"minimal":3}` 这种混排文档 Node 会留下 `{"minimal":3}`。
//! 这里在严格解析失败后再试一次：只把**字符串之外**、解析结果为无穷大的数字字面量改写成
//! `null`，其余原样——不动字符串内容，也不改变任何合法数字。

use serde_json::Value;

/// 解析 JSON；失败返回 `None`（对应 Node 的 `try { JSON.parse } catch { ... }`）。
pub fn parse_json_like_node(text: &str) -> Option<Value> {
    if let Ok(value) = serde_json::from_str::<Value>(text) {
        return Some(value);
    }
    serde_json::from_str::<Value>(&rewrite_out_of_range_numbers(text)).ok()
}

/// 把字符串之外、解析成无穷大的数字字面量替换成 `null`。
///
/// 只在严格解析已经失败时调用，所以即使扫描器把非法 JSON 的碎片当成数字也无所谓：
/// 改写后的文本仍然解析失败，最终与 Node 的 `catch` 分支一致。
fn rewrite_out_of_range_numbers(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.char_indices().peekable();
    let mut in_string = false;

    while let Some((_, ch)) = chars.next() {
        if in_string {
            out.push(ch);
            if ch == '\\' {
                // 转义序列整体跳过，避免把 `\"` 误判成字符串结束。
                if let Some((_, escaped)) = chars.next() {
                    out.push(escaped);
                }
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        if ch == '"' {
            in_string = true;
            out.push(ch);
            continue;
        }
        if ch == '-' || ch.is_ascii_digit() {
            let mut token = String::from(ch);
            while let Some(&(_, next)) = chars.peek() {
                if next.is_ascii_digit() || matches!(next, '+' | '-' | '.' | 'e' | 'E') {
                    token.push(next);
                    chars.next();
                } else {
                    break;
                }
            }
            if token.parse::<f64>().is_ok_and(f64::is_infinite) {
                out.push_str("null");
            } else {
                out.push_str(&token);
            }
            continue;
        }
        out.push(ch);
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_normal_documents_untouched() {
        assert_eq!(
            parse_json_like_node(r#"{"standard":3,"minimal":"x"}"#),
            Some(serde_json::json!({ "standard": 3, "minimal": "x" }))
        );
        // 字符串里的 "1e400" 不是数字字面量，不能被改写。
        assert_eq!(
            parse_json_like_node(r#"{"a":"1e400"}"#),
            Some(serde_json::json!({ "a": "1e400" }))
        );
    }

    #[test]
    fn maps_out_of_range_numbers_to_null() {
        assert_eq!(
            parse_json_like_node(r#"{"standard":1e400,"minimal":3}"#),
            Some(serde_json::json!({ "standard": null, "minimal": 3 }))
        );
        assert_eq!(
            parse_json_like_node(r#"{"standard":-1e400,"minimal":3}"#),
            Some(serde_json::json!({ "standard": null, "minimal": 3 }))
        );
    }

    #[test]
    fn invalid_json_stays_invalid() {
        assert_eq!(parse_json_like_node("{standard:3}"), None);
        assert_eq!(parse_json_like_node("not json"), None);
        assert_eq!(parse_json_like_node(""), None);
    }
}
