//! multi_edit 参数解析（对齐 `src/agent/multi-edit.ts`）。
//!
//! 同时支持两种形态：
//!   `{ path, edits: [{ oldString, newString, replaceAll? }] }`  ← 单文件（旧形态，保持兼容）
//!   `{ edits: [{ path, oldString, newString, replaceAll? }] }`  ← 跨文件（新形态）
//!
//! 同一文件的多条编辑按出现顺序归入一组；不同文件按首次出现顺序排列。
//! 解析放在独立模块里：tools / diff / runtime 三处都要用同一套规则，
//! 不能各写一份（审批预览与真实执行必须看到同一个分组）。
//!
//! 入参是 `unknown`，所以这里必须复刻 JS 的 `String()` / `Boolean()` / `??` 语义：
//! `path: 5` 会变成 `"5"`，`replaceAll: "false"` 是**真**，`oldString: []` 是 `""`。

use serde::Serialize;
use serde_json::Value;

/// `MultiEditItem`。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MultiEditItem {
    pub old_string: String,
    pub new_string: String,
    pub replace_all: bool,
}

/// `MultiEditGroup`。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MultiEditGroup {
    pub path: String,
    pub edits: Vec<MultiEditItem>,
}

/// `readMultiEditGroups` 的返回：分组，或一句可以直接回给模型的错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MultiEditOutcome {
    Groups(Vec<MultiEditGroup>),
    Error(String),
}

/// `String(number)` 的常用子集：NaN / ±Infinity / 整数 / 最短往返小数。
fn js_number_to_string(value: f64) -> String {
    if value.is_nan() {
        return "NaN".to_owned();
    }
    if value.is_infinite() {
        return if value > 0.0 {
            "Infinity".to_owned()
        } else {
            "-Infinity".to_owned()
        };
    }
    if value == 0.0 {
        // String(-0) 是 "0"，Rust 的 Display 会给 "-0"
        return "0".to_owned();
    }
    if value.fract() == 0.0 && value.abs() < 1e21 {
        return format!("{value:.0}");
    }
    format!("{value}")
}

/// `String(value)`。
fn js_string(value: &Value) -> String {
    match value {
        Value::Null => "null".to_owned(),
        Value::Bool(true) => "true".to_owned(),
        Value::Bool(false) => "false".to_owned(),
        Value::Number(number) => js_number_to_string(number.as_f64().unwrap_or(f64::NAN)),
        Value::String(text) => text.clone(),
        // `Array.prototype.toString` = join(",")，null / undefined 元素变空串
        Value::Array(items) => items
            .iter()
            .map(|item| match item {
                Value::Null => String::new(),
                other => js_string(other),
            })
            .collect::<Vec<_>>()
            .join(","),
        Value::Object(_) => "[object Object]".to_owned(),
    }
}

/// `Boolean(value)`。
fn js_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => {
            let number = number.as_f64().unwrap_or(f64::NAN);
            number != 0.0 && !number.is_nan()
        }
        Value::String(text) => !text.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

/// 取对象字段（`undefined` 即缺字段）。
fn field<'a>(object: &'a Value, key: &str) -> Option<&'a Value> {
    object.get(key)
}

/// `String(value ?? fallback)`。
fn string_or(value: Option<&Value>, fallback: &str) -> String {
    match value {
        None | Some(Value::Null) => fallback.to_owned(),
        Some(other) => js_string(other),
    }
}

/// `readMultiEditGroups(input: unknown)`。
pub fn read_multi_edit_groups(input: Option<&Value>) -> MultiEditOutcome {
    // `(input ?? {})`：非对象输入时 `.path` / `.edits` 都是 undefined，最终落到"edits 必须非空"
    let empty = Value::Object(serde_json::Map::new());
    let args = match input {
        None | Some(Value::Null) => &empty,
        Some(other) => other,
    };

    let fallback = string_or(field(args, "path"), "").trim().to_owned();
    let raw: Vec<&Value> = match field(args, "edits") {
        Some(Value::Array(items)) => items.iter().collect(),
        _ => Vec::new(),
    };
    if raw.is_empty() {
        return MultiEditOutcome::Error(
            "edits must be a non-empty array of { oldString, newString } (optionally path per edit)."
                .to_owned(),
        );
    }

    let mut groups: Vec<MultiEditGroup> = Vec::new();
    for (index, edit) in raw.into_iter().enumerate() {
        let edit = match edit {
            Value::Null => &empty,
            other => other,
        };
        let path = string_or(field(edit, "path"), &fallback).trim().to_owned();
        if path.is_empty() {
            return MultiEditOutcome::Error(format!(
                "edit #{} is missing \"path\" (give a top-level path or a path on every edit).",
                index + 1
            ));
        }
        let old_string = string_or(field(edit, "oldString"), "");
        if old_string.is_empty() {
            return MultiEditOutcome::Error(format!(
                "edit #{} is missing \"oldString\".",
                index + 1
            ));
        }
        let item = MultiEditItem {
            old_string,
            new_string: string_or(field(edit, "newString"), ""),
            replace_all: field(edit, "replaceAll").is_some_and(js_truthy),
        };
        match groups.iter_mut().find(|group| group.path == path) {
            Some(group) => group.edits.push(item),
            None => groups.push(MultiEditGroup {
                path,
                edits: vec![item],
            }),
        }
    }
    MultiEditOutcome::Groups(groups)
}

/// `multiEditPaths`：涉及的所有路径（保持首次出现顺序）；参数非法时返回空数组。
pub fn multi_edit_paths(input: Option<&Value>) -> Vec<String> {
    match read_multi_edit_groups(input) {
        MultiEditOutcome::Groups(groups) => groups.into_iter().map(|group| group.path).collect(),
        MultiEditOutcome::Error(_) => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_legacy_single_file_shape_groups_under_the_top_level_path() {
        let input = json!({ "path": " a.ts ", "edits": [{ "oldString": "x", "newString": "y" }] });
        let MultiEditOutcome::Groups(groups) = read_multi_edit_groups(Some(&input)) else {
            panic!("应当解析成功");
        };
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].path, "a.ts");
        assert_eq!(groups[0].edits[0].old_string, "x");
        assert!(!groups[0].edits[0].replace_all);
    }

    #[test]
    fn cross_file_edits_keep_first_appearance_order() {
        let input = json!({
            "edits": [
                { "path": "b.ts", "oldString": "1", "newString": "2" },
                { "path": "a.ts", "oldString": "3", "newString": "4" },
                { "path": "b.ts", "oldString": "5", "newString": "6" }
            ]
        });
        let MultiEditOutcome::Groups(groups) = read_multi_edit_groups(Some(&input)) else {
            panic!("应当解析成功");
        };
        assert_eq!(
            groups
                .iter()
                .map(|group| group.path.as_str())
                .collect::<Vec<_>>(),
            vec!["b.ts", "a.ts"]
        );
        assert_eq!(groups[0].edits.len(), 2);
    }

    #[test]
    fn javascript_coercions_are_reproduced() {
        let input = json!({
            "edits": [{ "path": 5, "oldString": 1.5, "newString": [1, null, 2], "replaceAll": "false" }]
        });
        let MultiEditOutcome::Groups(groups) = read_multi_edit_groups(Some(&input)) else {
            panic!("应当解析成功");
        };
        assert_eq!(groups[0].path, "5");
        assert_eq!(groups[0].edits[0].old_string, "1.5");
        assert_eq!(groups[0].edits[0].new_string, "1,,2");
        // 非空字符串都是真值
        assert!(groups[0].edits[0].replace_all);
    }

    #[test]
    fn invalid_inputs_return_a_sentence_the_model_can_act_on() {
        assert_eq!(
            read_multi_edit_groups(None),
            MultiEditOutcome::Error(
                "edits must be a non-empty array of { oldString, newString } (optionally path per edit)."
                    .to_owned()
            )
        );
        let missing_path = json!({ "edits": [{ "oldString": "x" }] });
        assert_eq!(
            read_multi_edit_groups(Some(&missing_path)),
            MultiEditOutcome::Error(
                "edit #1 is missing \"path\" (give a top-level path or a path on every edit)."
                    .to_owned()
            )
        );
        let missing_old =
            json!({ "path": "a", "edits": [{ "newString": "x" }, { "oldString": "y" }] });
        assert_eq!(
            read_multi_edit_groups(Some(&missing_old)),
            MultiEditOutcome::Error("edit #1 is missing \"oldString\".".to_owned())
        );
        assert!(multi_edit_paths(Some(&missing_old)).is_empty());
    }
}
