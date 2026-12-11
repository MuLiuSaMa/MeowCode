//! `ask_user` 题目的归一化（对齐 `src/agent/ask-questions.ts`，纯函数）。
//!
//! 工具 schema 声明 `options: string[]`，模型却常按「卡片」直觉写成 `[{ label, description }]`；
//! 早期实现直接 `String(option)`，于是选项与答案双向暴露成 `[object Object]`。这里统一拍平成
//! 「文本 + 等长描述」——**取不到文本的选项整条丢掉**，绝不给用户看占位符。

use serde_json::{Map, Value};

use meow_store::js::{trim_js, utf16_len};

/// 选项里可能是文本的键（有 label 时 label 才是给人看的）。
const LABEL_KEYS: [&str; 6] = ["label", "text", "title", "value", "option", "name"];
/// 选项里可能是补充说明的键。
const DESC_KEYS: [&str; 6] = [
    "description",
    "detail",
    "hint",
    "desc",
    "note",
    "explanation",
];

/// `text.slice(0, limit)`：按 UTF-16 码元切。
fn slice_head(text: &str, limit: usize) -> String {
    if utf16_len(text) <= limit {
        return text.to_owned();
    }
    let taken: Vec<u16> = text.encode_utf16().take(limit).collect();
    String::from_utf16_lossy(&taken)
}

/// `String(number)`：整数直出；`|x| ≥ 1e21` 或 `< 1e-6` 用科学计数法（JS 的 `1e+21`）。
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

/// `firstText`：字符串要 trim 后非空才用（并截断）；数字直接 `String(value)`（不截断）。
fn first_text(record: &Map<String, Value>, keys: &[&str], limit: usize) -> String {
    for key in keys {
        match record.get(*key) {
            Some(Value::String(text)) if !trim_js(text).is_empty() => {
                return slice_head(trim_js(text), limit);
            }
            Some(Value::Number(number)) => {
                if let Some(value) = number.as_f64() {
                    return js_number_to_string(value);
                }
            }
            _ => {}
        }
    }
    String::new()
}

/// 选项的显示文本：字符串/数字/布尔直接用，对象按 label→text→title→value 取第一个非空。
pub fn ask_option_label(raw: &Value, limit: usize) -> String {
    match raw {
        Value::String(text) => slice_head(trim_js(text), limit),
        Value::Number(number) => number.as_f64().map(js_number_to_string).unwrap_or_default(),
        Value::Bool(flag) => flag.to_string(),
        // `!raw || typeof raw !== "object" || Array.isArray(raw)`
        Value::Object(record) => first_text(record, &LABEL_KEYS, limit),
        _ => String::new(),
    }
}

/// 选项的补充说明：只有对象形态才有。
pub fn ask_option_description(raw: &Value, limit: usize) -> String {
    match raw {
        Value::Object(record) => first_text(record, &DESC_KEYS, limit),
        _ => String::new(),
    }
}

/// 归一化工具参数为题目列表：最多 4 题、每题最多 4 个选项；兼容旧的单题写法。
///
/// 输出对象的键序是契约：`question`、`options`、`descriptions`（只在有非空描述时出现）。
pub fn normalize_ask_questions(raw: &Value) -> Vec<Value> {
    let record = raw.as_object();
    let list: Vec<Value> = match record.and_then(|map| map.get("questions")) {
        Some(Value::Array(items)) => items.iter().take(4).cloned().collect(),
        _ => {
            let single = record
                .and_then(|map| map.get("question"))
                .and_then(Value::as_str)
                .is_some_and(|question| !trim_js(question).is_empty());
            if single {
                vec![raw.clone()]
            } else {
                Vec::new()
            }
        }
    };

    let mut out = Vec::new();
    for item in list {
        let item = if item.is_null() {
            Value::Object(Map::new())
        } else {
            item
        };
        let Some(record) = item.as_object() else {
            continue;
        };
        let question = match record.get("question").and_then(Value::as_str) {
            Some(text) => slice_head(trim_js(text), 500),
            None => String::new(),
        };
        if question.is_empty() {
            continue;
        }
        let mut options: Vec<Value> = Vec::new();
        let mut descriptions: Vec<Value> = Vec::new();
        if let Some(Value::Array(items)) = record.get("options") {
            for option in items.iter().take(4) {
                let label = ask_option_label(option, 120);
                if label.is_empty() {
                    continue;
                }
                descriptions.push(Value::String(ask_option_description(option, 200)));
                options.push(Value::String(label));
            }
        }
        let mut entry = Map::new();
        entry.insert("question".to_owned(), Value::String(question));
        entry.insert("options".to_owned(), Value::Array(options));
        if descriptions
            .iter()
            .any(|value| value.as_str().is_some_and(|text| !text.is_empty()))
        {
            entry.insert("descriptions".to_owned(), Value::Array(descriptions));
        }
        out.push(Value::Object(entry));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn labels_never_degrade_to_object_object() {
        assert_eq!(ask_option_label(&json!("  文本  "), 120), "文本");
        assert_eq!(ask_option_label(&json!(42), 120), "42");
        assert_eq!(ask_option_label(&json!(true), 120), "true");
        assert_eq!(ask_option_label(&json!(null), 120), "");
        assert_eq!(ask_option_label(&json!(["a"]), 120), "");
        assert_eq!(ask_option_label(&json!({ "label": "L" }), 120), "L");
        assert_eq!(
            ask_option_label(&json!({ "text": "T", "label": "" }), 120),
            "T"
        );
        assert_eq!(ask_option_label(&json!({ "value": 7 }), 120), "7");
        assert_eq!(ask_option_label(&json!({ "other": "x" }), 120), "");
    }

    #[test]
    fn descriptions_only_come_from_objects() {
        assert_eq!(ask_option_description(&json!("plain"), 200), "");
        assert_eq!(
            ask_option_description(&json!({ "description": " d " }), 200),
            "d"
        );
        assert_eq!(ask_option_description(&json!({ "hint": "h" }), 200), "h");
    }

    #[test]
    fn questions_are_capped_and_filtered() {
        let raw = json!({
            "questions": [
                { "question": " Q1 ", "options": ["a", { "label": "b", "description": "d" }, { "nope": 1 }, 5] },
                { "question": "   " },
                { "question": "Q3", "options": [] },
                { "question": "Q4" },
                { "question": "Q5" }
            ]
        });
        let result = normalize_ask_questions(&raw);
        // 先 slice(0,4) 再丢掉空题：5 题取前 4，其中一题是空 question → 3 条
        assert_eq!(result.len(), 3);
        assert_eq!(result[0]["question"], "Q1");
        assert_eq!(result[0]["options"], json!(["a", "b", "5"]));
        assert_eq!(result[0]["descriptions"], json!(["", "d", ""]));
        assert_eq!(result[1]["question"], "Q3");
        assert!(result[1].get("descriptions").is_none());
        assert_eq!(result[1]["options"], json!([]));
        assert_eq!(result[2]["question"], "Q4");
    }

    #[test]
    fn legacy_single_question_shape_still_works() {
        let raw = json!({ "question": "legacy?", "options": ["yes", "no"] });
        let result = normalize_ask_questions(&raw);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0]["options"], json!(["yes", "no"]));
        // 没有描述时不带 descriptions 键
        assert!(result[0].get("descriptions").is_none());
    }

    #[test]
    fn empty_input_yields_no_questions() {
        assert!(normalize_ask_questions(&json!({})).is_empty());
        assert!(normalize_ask_questions(&json!({ "question": "   " })).is_empty());
        assert!(normalize_ask_questions(&json!({ "questions": "nope" })).is_empty());
    }
}
