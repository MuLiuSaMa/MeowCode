//! JS 语义小工具：模板串里的数字、`String(value)`、`path.basename` / `path.extname`。
//!
//! 只读工具的输出里有大量「JS 特有」的写法：`` `${n}` `` 对小数与 NaN 的打印、
//! `String(undefined)` 得到 `"undefined"`、`extname(".hidden")` 得到空串。
//! 这些只要差一个字符，模型看到的文本就与 Node 不一致，契约就会红。

use serde_json::Value;

pub use meow_context::js::number_to_string;

/// `text.length` / `text.slice(0, keep)` 按 UTF-16 码元计。
pub fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// `text.slice(0, keep)`：切在代理对中间时 Node 会留一个落单代理项，
/// Rust 只能还原成 U+FFFD——与仓库里其它 UTF-16 切片的偏差同款（fixture 避开这种情况）。
pub fn slice_head(text: &str, keep: usize) -> String {
    let taken: Vec<u16> = text.encode_utf16().take(keep).collect();
    String::from_utf16_lossy(&taken)
}

/// `Number.prototype.toFixed(1)`。
///
/// Rust 的 `{:.1}` 在「精确值恰好落在两个十进制中间」时取偶，而 JS 取较大者；
/// 本 crate 只有「整数字节数 / 2^20」这一个调用点，而 `size / 2^20` 恰好落在
/// `odd / 20` 上时 `size = odd * 2^18 / 5` 不是整数——所以平局不可能发生，直接用 `{:.1}`。
pub fn to_fixed_1(value: f64) -> String {
    if value.is_nan() {
        return "NaN".to_owned();
    }
    if value.is_infinite() {
        return if value > 0.0 { "Infinity" } else { "-Infinity" }.to_owned();
    }
    // |x| >= 1e21 时 JS 的 toFixed 直接回落到 ToString
    if value.abs() >= 1e21 {
        return number_to_string(value);
    }
    format!("{value:.1}")
}

/// `String(value)`：键缺失（undefined）与 `null` 打印出来的字符串并不相同，
/// `read_file` 的 `String(args.path)` 就靠这个把「没传 path」变成 `"undefined"`。
pub fn js_string(value: Option<&Value>) -> String {
    match value {
        None => "undefined".to_owned(),
        Some(Value::Null) => "null".to_owned(),
        Some(Value::Bool(flag)) => flag.to_string(),
        Some(Value::Number(number)) => number_to_string(number.as_f64().unwrap_or(f64::NAN)),
        Some(Value::String(text)) => text.clone(),
        // `String(array)` 走 join(",")；`String(object)` 是 "[object Object]"
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| match item {
                Value::Null => String::new(),
                other => js_string(Some(other)),
            })
            .collect::<Vec<_>>()
            .join(","),
        Some(Value::Object(_)) => "[object Object]".to_owned(),
    }
}

fn is_path_separator(character: char) -> bool {
    character == '/' || (cfg!(windows) && character == '\\')
}

/// `"C:xxxx"` 的盘符前缀：`path.win32` 的 basename / extname 从第 3 个字符开始扫。
fn strip_drive_prefix(value: &str) -> &str {
    if !cfg!(windows) {
        return value;
    }
    let bytes = value.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return &value[2..];
    }
    value
}

/// `path.basename(value)`：只切最后一个分隔符之后的片段（不去掉尾部分隔符之后的空串规则
/// 由 Node 的循环决定——尾部连续分隔符会被吞掉）。
pub fn node_basename(value: &str) -> String {
    let value = strip_drive_prefix(value);
    let trimmed = value.trim_end_matches(is_path_separator);
    match trimmed.rfind(is_path_separator) {
        Some(index) => trimmed[index + 1..].to_owned(),
        None => trimmed.to_owned(),
    }
}

/// `path.extname(value)`。
///
/// 与 `meow-server` 的 `node_extname` 同一份实现：点在片段开头（`".mp4"`）不是扩展名，
/// `".."` 也回空串（Node 的 preDotState 规则），其余回最后一个点起的子串。
pub fn node_extname(value: &str) -> String {
    let value = strip_drive_prefix(value);
    let component = match value.rfind(is_path_separator) {
        Some(index) => &value[index + 1..],
        None => value,
    };
    let Some(dot) = component.rfind('.') else {
        return String::new();
    };
    if dot == 0 {
        return String::new();
    }
    if component[..dot].bytes().all(|byte| byte == b'.') && dot + 1 == component.len() && dot == 1 {
        return String::new();
    }
    component[dot..].to_owned()
}

/// `Number(value ?? fallback) || fallback` 这一类「先转数字再判假」的写法：
/// 缺失 / null 走 `??`（用 `fallback`），其余按 `ToNumber` 转。
pub fn number_or(value: Option<&Value>, fallback: f64) -> f64 {
    match value {
        None | Some(Value::Null) => fallback,
        Some(other) => meow_context::js::to_number(other),
    }
}

/// `String(value ?? "")`：nullish 先落成空串，再走 `String()`。
///
/// `glob` / `grep` 的 pattern 就是这么取的——没传 pattern 时 Node 得到空串（直接报错），
/// 而不是 `String(undefined)` 的 `"undefined"`。
pub fn js_string_coalesce(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(other) => js_string(Some(other)),
    }
}

/// `Number(value ?? fallback)`（不判假）：`normalizeResults` 用它先取值再单独判有限性。
pub fn number_coalesce(value: Option<&Value>, fallback: f64) -> f64 {
    number_or(value, fallback)
}

/// JS 的 `||`：数字假值是 0 / NaN / -0。
pub fn or_fallback(value: f64, fallback: f64) -> f64 {
    if value == 0.0 || value.is_nan() {
        fallback
    } else {
        value
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn basename_and_extname_match_node() {
        assert_eq!(node_basename("a.txt"), "a.txt");
        assert_eq!(node_basename("dir/a.TXT"), "a.TXT");
        assert_eq!(node_basename("dir/"), "dir");
        assert_eq!(node_basename(""), "");
        assert_eq!(node_extname("a.txt"), ".txt");
        assert_eq!(node_extname("a"), "");
        assert_eq!(node_extname(".hidden"), "");
        assert_eq!(node_extname("a.b.c"), ".c");
        assert_eq!(node_extname("a."), ".");
        assert_eq!(node_extname(".."), "");
        assert_eq!(node_extname("a..b"), ".b");
        assert_eq!(node_extname("..txt"), ".txt");
        assert_eq!(node_extname("..."), ".");
        assert_eq!(node_extname("dir/a.TXT"), ".TXT");
    }

    #[test]
    fn js_string_prints_missing_and_null_differently() {
        assert_eq!(js_string(None), "undefined");
        assert_eq!(js_string(Some(&Value::Null)), "null");
        assert_eq!(js_string(Some(&json!(3))), "3");
        assert_eq!(js_string(Some(&json!(1.5))), "1.5");
        assert_eq!(js_string(Some(&json!(true))), "true");
        assert_eq!(js_string(Some(&json!(["a", "b"]))), "a,b");
        assert_eq!(js_string(Some(&json!({"a": 1}))), "[object Object]");
    }

    #[test]
    fn to_fixed_1_matches_js_for_megabyte_values() {
        assert_eq!(to_fixed_1(4.0), "4.0");
        assert_eq!(to_fixed_1(0.125), "0.1");
        assert_eq!(to_fixed_1(4.000000953674316), "4.0");
        assert_eq!(to_fixed_1(0.0), "0.0");
    }

    #[test]
    fn number_coercion_follows_nullish_and_falsy_rules() {
        assert_eq!(number_or(None, 1.0), 1.0);
        assert_eq!(number_or(Some(&Value::Null), 1.0), 1.0);
        assert_eq!(number_or(Some(&json!("3")), 1.0), 3.0);
        assert!(number_or(Some(&json!("abc")), 1.0).is_nan());
        assert_eq!(or_fallback(0.0, 400.0), 400.0);
        assert_eq!(or_fallback(f64::NAN, 400.0), 400.0);
        assert_eq!(or_fallback(2.0, 400.0), 2.0);
    }
}
