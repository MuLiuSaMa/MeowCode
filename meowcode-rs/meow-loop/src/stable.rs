//! 稳定 JSON 序列化（↔ `loop-guard.ts` 的 `stableJson` 与 `turn-budget.ts` 的 `stableArgs`）。
//!
//! 判重的键必须与「模型换了键序」无关：`{"a":1,"b":2}` 与 `{"b":2,"a":1}` 是同一个调用，
//! 参数微变（多一个空格、值差 1）才该重新计数。两份 Node 实现是同一段代码的两个副本，
//! 这里收成一份，避免 Rust 侧出现「一半排序一半不排序」。
//!
//! 键序按 **UTF-16 码元**比较（JS 的 `a < b` 就是这条），不是 UTF-8 字节序：
//! 补充平面字符（emoji）的代理对是 0xD800–0xDFFF，在 UTF-16 里排在 U+E000 之前，
//! 在 UTF-8 字节序里却排在后面。键里出现 emoji 时两种排序会给出不同的键序，
//! 进而算出不同的判重键——用 UTF-8 排序的 `sort` 在这里是错的。

use std::cmp::Ordering;

use serde_json::Value;

use meow_context::js;

/// JS 字符串比较：逐 UTF-16 码元比大小。
pub fn utf16_cmp(left: &str, right: &str) -> Ordering {
    left.encode_utf16().cmp(right.encode_utf16())
}

/// `JSON.stringify` 的字符串外壳。
///
/// 转义规则（`"` `\`、`\b \t \n \f \r`、其余 <0x20 走 `\u00xx`、非 ASCII 原样）已经在
/// `js::stringify` 里逐字节对齐过，这里直接借它给单个字符串加引号，不再抄一遍转义表。
fn quote(text: &str) -> String {
    js::stringify(&Value::String(text.to_owned()))
}

/// 稳定 JSON 序列化：对象键排序后拼接，避免模型换键序导致判重失效。
///
/// Node 版会过滤值为 `undefined` 的键；`serde_json` 没有 `undefined`，缺键即缺键，
/// 所以这里不需要那一步。
pub fn stable_json(value: &Value) -> String {
    match value {
        Value::Null => "null".to_owned(),
        Value::Bool(true) => "true".to_owned(),
        Value::Bool(false) => "false".to_owned(),
        // 非有限数没有 JSON 表示，与 `JSON.stringify` 一样落成 `null`。
        Value::Number(number) => js::number_to_json(number.as_f64().unwrap_or(f64::NAN)),
        Value::String(text) => quote(text),
        Value::Array(items) => {
            let parts: Vec<String> = items.iter().map(stable_json).collect();
            format!("[{}]", parts.join(","))
        }
        Value::Object(object) => {
            let mut entries: Vec<(&String, &Value)> = object.iter().collect();
            entries.sort_by(|(left, _), (right, _)| utf16_cmp(left, right));
            let parts: Vec<String> = entries
                .into_iter()
                .map(|(key, item)| format!("{}:{}", quote(key), stable_json(item)))
                .collect();
            format!("{{{}}}", parts.join(","))
        }
    }
}

/// 稳定序列化工具参数（`turn-budget.ts` 的 `stableArgs`）。
///
/// 入参是**原始 JSON 文本**：解析成功就按键排序重建；解析失败退回 `raw.trim()`——
/// 模型偶尔会传半截 JSON，那时「文本本身」就是它的参数，trim 掉首尾空白即唯一可比的形态。
pub fn stable_args(raw: &str) -> String {
    // `JSON.parse(raw || "{}")`：空串是 falsy，按空对象解析而不是报错。
    let text = if raw.is_empty() { "{}" } else { raw };
    match serde_json::from_str::<Value>(text) {
        Ok(value) => stable_json(&value),
        Err(_) => meow_store::js::trim_js(raw).to_owned(),
    }
}

/// FNV-1a 指纹：循环状态里不存全文，只存 32 位哈希（按 UTF-16 码元）。
///
/// 必须按 UTF-16 迭代而不是 `str::chars()`：`charCodeAt` 对代理对取的是两个码元，
/// 用码点算出来的哈希和 Node 不一样，跨语言比对时会表现为「明明同一条输出却不同指纹」。
pub fn output_fingerprint(text: &str) -> String {
    let mut hash: u32 = 0x811c_9dc5;
    for unit in text.encode_utf16() {
        hash ^= u32::from(unit);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    // `(hash >>> 0).toString(16)`：无符号 32 位、小写、无前导零。
    format!("{hash:x}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn stable_json_sorts_keys_by_utf16_code_units() {
        assert_eq!(
            stable_json(&json!({"b": 1, "a": 2, "c": {"z": true, "y": null}})),
            r#"{"a":2,"b":1,"c":{"y":null,"z":true}}"#
        );
        // 😀 是 \(\uD83D\uDE00\)，UTF-16 里排在 \uFFFF 之前；按 UTF-8 字节序会反过来。
        assert_eq!(stable_json(&json!({"￿": 1, "😀": 2})), "{\"😀\":2,\"￿\":1}");
    }

    #[test]
    fn stable_json_matches_json_stringify_for_primitives() {
        assert_eq!(stable_json(&json!(null)), "null");
        assert_eq!(stable_json(&json!(1.5)), "1.5");
        assert_eq!(stable_json(&json!(1e21)), "1e+21");
        assert_eq!(stable_json(&json!("a\"b\n")), "\"a\\\"b\\n\"");
        assert_eq!(stable_json(&json!([1, "x", null])), "[1,\"x\",null]");
    }

    #[test]
    fn stable_args_falls_back_to_the_trimmed_text() {
        assert_eq!(stable_args(""), "{}");
        assert_eq!(stable_args("   "), "");
        assert_eq!(stable_args("  {not json  "), "{not json");
        assert_eq!(stable_args(r#"{"b":2,"a":1}"#), r#"{"a":1,"b":2}"#);
    }

    #[test]
    fn fingerprint_is_utf16_based_and_lowercase_hex() {
        // 与 Node 的录值一致：空串是 FNV 偏移基，😀 按两个代理码元。
        assert_eq!(output_fingerprint(""), "811c9dc5");
        // 同一个码点按 UTF-16 迭代只能有一种哈希（代理对是编码细节，不是调用方能控制的输入）。
        assert_eq!(output_fingerprint("😀"), output_fingerprint("\u{1F600}"));
    }
}
