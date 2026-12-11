//! 召回层（↔ `src/agent/learning/recall.ts`）。
//!
//! Node 的召回**没有时间衰减、没有多信号加权**：先按生命周期过滤（`retired` 跳过），
//! 再按 trigger 做纯字符串匹配，按 `confidence` 降序稳定排序，最后按「3 条 / 600 个
//! UTF-16 码元」剪裁。`confidence` 是写入时算好的，召回只消费它。
//!
//! 两处预算分开：
//!
//! - 回合内注记：最多 [`MAX_RECALL_ITEMS`] 条、正文合计 [`MAX_RECALL_CHARS`] 码元；
//! - `system[1]` 用户模型段：最多 12 条、整段 [`MAX_PROFILE_SECTION_CHARS`] 码元。
//!
//! 15% 对照组与「同一批命中不重复注入」在 `index.ts` 的会话钩子里，不在这一层。

use std::cmp::Ordering;

use meow_session::json::{JsObject, JsString, JsValue};
use meow_store::js::{to_lower_js, trim_js, utf16_len};
use regex::{Regex, RegexBuilder};
use std::sync::OnceLock;

use crate::json::{js_to_number, js_to_string, number_text};

/// 回合内召回预算：3 条 / 600 字符。
pub const MAX_RECALL_ITEMS: usize = 3;
/// 回合内召回预算的字符上限（UTF-16 码元）。
pub const MAX_RECALL_CHARS: usize = 600;
/// `system[1]` 里用户模型段的预算。
pub const MAX_PROFILE_SECTION_CHARS: usize = 1_200;

/// 召回匹配用的上下文：用户这句话 + 本回合的命令与错误。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RecallContext {
    pub text: String,
    pub commands: Vec<String>,
    pub errors: Vec<String>,
}

// ---------------------------------------------------------------------------
// 用户模型段（system[1]）
// ---------------------------------------------------------------------------

fn status_rank(item: &JsValue) -> i32 {
    match item.get("status") {
        Some(JsValue::String(text)) if text.to_string_lossy() == "active" => 0,
        Some(JsValue::String(text)) if text.to_string_lossy() == "tentative" => 1,
        Some(JsValue::String(text)) if text.to_string_lossy() == "retired" => 2,
        _ => 9,
    }
}

fn is_retired(item: &JsValue) -> bool {
    matches!(item.get("status"), Some(JsValue::String(text)) if text.to_string_lossy() == "retired")
}

/// 把 profile 渲染成 system 指令段；空 profile 返回 `None`。
pub fn build_learned_preferences_section(profile: &JsValue) -> Option<String> {
    let empty: Vec<JsValue> = Vec::new();
    let traits = profile
        .get("traits")
        .and_then(JsValue::as_array)
        .unwrap_or(&empty);
    let mut visible: Vec<&JsValue> = traits.iter().filter(|trait_| !is_retired(trait_)).collect();
    visible.sort_by_key(|trait_| status_rank(trait_));
    visible.truncate(12);
    if visible.is_empty() {
        return None;
    }

    let mut lines = vec![
        "## Learned preferences".to_owned(),
        String::new(),
        "These were learned from past sessions. AGENTS.md and project rules win on conflict."
            .to_owned(),
    ];
    let mut used = utf16_len(&lines.join("\n"));
    for trait_ in visible {
        let statement = js_to_string(trait_.get("statement").unwrap_or(&JsValue::Undefined));
        let line = format!("- {statement}");
        if used + utf16_len(&line) > MAX_PROFILE_SECTION_CHARS {
            lines.push("- ... [more preferences omitted]".to_owned());
            break;
        }
        lines.push(line);
        used += utf16_len(lines.last().expect("刚推入")) + 1;
    }
    Some(lines.join("\n"))
}

/// 设置页展示用：按维度分组，附置信度；组与组内顺序都按首次出现。
pub fn summarize_traits(traits: &[JsValue]) -> JsValue {
    let mut groups: Vec<(String, JsValue, Vec<JsValue>)> = Vec::new();
    for trait_ in traits {
        if is_retired(trait_) {
            continue;
        }
        let dimension = trait_
            .get("dimension")
            .cloned()
            .unwrap_or(JsValue::Undefined);
        let key = map_key(&dimension);
        if let Some(group) = groups.iter_mut().find(|(existing, _, _)| *existing == key) {
            group.2.push(trait_.clone());
        } else {
            groups.push((key, dimension, vec![trait_.clone()]));
        }
    }
    JsValue::Array(
        groups
            .into_iter()
            .map(|(_, dimension, items)| {
                let mut object = JsObject::new();
                object.set("dimension", dimension);
                object.set("items", JsValue::Array(items));
                JsValue::Object(object)
            })
            .collect(),
    )
}

fn map_key(value: &JsValue) -> String {
    match value {
        JsValue::Undefined => "undefined".to_owned(),
        JsValue::Null => "null".to_owned(),
        JsValue::String(text) => format!("string:{}", text.to_string_lossy()),
        JsValue::Number(number) => format!("number:{}", number_text(*number)),
        JsValue::Bool(flag) => format!("bool:{flag}"),
        JsValue::Array(_) => "array".to_owned(),
        JsValue::Object(_) => "object".to_owned(),
    }
}

// ---------------------------------------------------------------------------
// trigger 匹配
// ---------------------------------------------------------------------------

/// 极简 glob → 正则：只支持 `*` 与 `**`，与 Node 一样是**不锚定**的 `i` 正则。
pub fn glob_to_regexp(pattern: &str) -> Option<Regex> {
    let trimmed = trim_js(pattern);
    if trimmed.is_empty() {
        return None;
    }
    let mut source = String::with_capacity(trimmed.len());
    let characters: Vec<char> = trimmed.chars().collect();
    let mut index = 0;
    while index < characters.len() {
        let character = characters[index];
        if character == '*' {
            if characters.get(index + 1) == Some(&'*') {
                source.push_str(".*");
                index += 2;
            } else {
                source.push_str("[^/\\\\]*");
                index += 1;
            }
            continue;
        }
        if matches!(
            character,
            '.' | '+' | '^' | '$' | '{' | '}' | '(' | ')' | '|' | '[' | ']' | '\\'
        ) {
            source.push('\\');
        }
        source.push(character);
        index += 1;
    }
    RegexBuilder::new(&source)
        .case_insensitive(true)
        .build()
        .ok()
}

fn matches_trigger(item: &JsValue, context: &RecallContext) -> bool {
    let Some(trigger) = item.get("trigger").and_then(JsValue::as_object) else {
        return false;
    };
    let text = &context.text;

    if let Some(needle) = string_field(trigger, "command").filter(|value| !value.is_empty()) {
        let needle = to_lower_js(&needle);
        if context
            .commands
            .iter()
            .any(|command| to_lower_js(command).contains(&needle))
        {
            return true;
        }
        if to_lower_js(text).contains(&needle) {
            return true;
        }
    }
    if let Some(needle) = string_field(trigger, "error").filter(|value| !value.is_empty()) {
        let needle = to_lower_js(&needle);
        if context
            .errors
            .iter()
            .any(|error| to_lower_js(error).contains(&needle))
        {
            return true;
        }
        if to_lower_js(text).contains(&needle) {
            return true;
        }
    }
    if let Some(keyword) = string_field(trigger, "keyword").filter(|value| !value.is_empty()) {
        if text.contains(&keyword) {
            return true;
        }
    }
    if let Some(source) = string_field(trigger, "regex").filter(|value| !value.is_empty()) {
        if let Some(regex) = crate::regexp::compile_js(&source, true) {
            if regex.is_match(text) {
                return true;
            }
        }
    }
    if let Some(pattern) = string_field(trigger, "filePattern").filter(|value| !value.is_empty()) {
        if let Some(regex) = glob_to_regexp(&pattern) {
            if candidates(text)
                .iter()
                .any(|candidate| regex.is_match(candidate))
            {
                return true;
            }
            let stem = pattern.replace(['*', '/'], "");
            let stem = stem.strip_prefix('*').unwrap_or(&stem);
            if !stem.is_empty() {
                let stem = stem.strip_prefix('.').unwrap_or(stem);
                if text.contains(stem) {
                    return true;
                }
            }
        }
    }
    false
}

fn string_field(object: &JsObject, key: &str) -> Option<String> {
    match object.get(key) {
        Some(JsValue::String(text)) => text.to_utf8(),
        _ => None,
    }
}

fn candidates(text: &str) -> Vec<&str> {
    static CANDIDATE: OnceLock<Regex> = OnceLock::new();
    let regex = CANDIDATE.get_or_init(|| {
        Regex::new(r"[0-9A-Za-z_./\\-]+\.[0-9A-Za-z]+").expect("候选文件正则必须能编译")
    });
    regex.find_iter(text).map(|found| found.as_str()).collect()
}

// ---------------------------------------------------------------------------
// 召回主流程
// ---------------------------------------------------------------------------

/// 按 trigger 命中经验，按置信度降序取前 N 条，超预算的跳过。
pub fn match_guidelines(items: &[JsValue], context: &RecallContext) -> Vec<JsValue> {
    let mut matched: Vec<&JsValue> = items
        .iter()
        .filter(|item| !is_retired(item))
        .filter(|item| matches_trigger(item, context))
        .collect();
    matched.sort_by(|left, right| {
        let left_confidence = left.get("confidence").map_or(f64::NAN, js_to_number);
        let right_confidence = right.get("confidence").map_or(f64::NAN, js_to_number);
        let difference = right_confidence - left_confidence;
        if difference.is_nan() {
            Ordering::Equal
        } else if difference < 0.0 {
            Ordering::Less
        } else if difference > 0.0 {
            Ordering::Greater
        } else {
            Ordering::Equal
        }
    });

    let mut kept = Vec::new();
    let mut used = 0usize;
    for item in matched {
        if kept.len() >= MAX_RECALL_ITEMS {
            break;
        }
        let length = item
            .get("text")
            .and_then(JsValue::as_string)
            .map_or(0, JsString::len);
        if used + length > MAX_RECALL_CHARS {
            continue;
        }
        kept.push(item.clone());
        used += length + 2;
    }
    kept
}

/// 渲染回合内召回注记；没有命中返回 `None`。
pub fn build_recall_note(guidelines: &[JsValue]) -> Option<String> {
    if guidelines.is_empty() {
        return None;
    }
    let mut lines = vec![
        "[learning] Relevant lessons from past sessions (apply unless they conflict with project rules):"
            .to_owned(),
    ];
    for item in guidelines {
        lines.push(format!(
            "- {}",
            js_to_string(item.get("text").unwrap_or(&JsValue::Undefined))
        ));
    }
    lines.push("Do not narrate this note to the user.".to_owned());
    Some(lines.join("\n"))
}

/// 学完之后的提示：让模型知道知识库变了，不用它复述。
pub fn format_learning_notice(applied: &[String]) -> Option<String> {
    if applied.is_empty() {
        return None;
    }
    let lines = [format!("learned {}", applied.join(", "))];
    Some(
        [
            format!(
                "[learning] Background learning updated the knowledge base: {}.",
                lines.join("; ")
            ),
            "New skills appear in the skill index from the next session; guidelines are recalled by trigger."
                .to_owned(),
            "Do not narrate this notice to the user.".to_owned(),
        ]
        .join(" "),
    )
}

/// 召回结果的稳定指纹：同一批命中不重复注入。
pub fn recall_key(guidelines: &[JsValue]) -> String {
    struct Id {
        undefined: bool,
        sort: JsString,
        join: String,
    }
    let mut ids: Vec<Id> = guidelines
        .iter()
        .map(|item| match item.get("id") {
            None | Some(JsValue::Undefined) => Id {
                undefined: true,
                sort: JsString::default(),
                join: String::new(),
            },
            Some(JsValue::Null) => Id {
                undefined: false,
                sort: JsString::from("null"),
                join: String::new(),
            },
            Some(value) => {
                let text = js_to_string(value);
                Id {
                    undefined: false,
                    sort: JsString::from(text.as_str()),
                    join: text,
                }
            }
        })
        .collect();
    ids.sort_by(|left, right| match (left.undefined, right.undefined) {
        (true, true) => Ordering::Equal,
        (true, false) => Ordering::Greater,
        (false, true) => Ordering::Less,
        (false, false) => left.sort.units().cmp(right.sort.units()),
    });
    ids.into_iter()
        .map(|id| id.join)
        .collect::<Vec<_>>()
        .join(",")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_glob_is_none() {
        assert!(glob_to_regexp("").is_none());
        assert!(glob_to_regexp("   ").is_none());
    }

    #[test]
    fn globs_are_unanchored_and_case_insensitive() {
        assert!(
            glob_to_regexp("**/*.test.ts")
                .unwrap()
                .is_match("src/a.test.ts")
        );
        assert!(glob_to_regexp("*.md").unwrap().is_match("xREADME.md"));
        assert!(
            glob_to_regexp("**/*.test.ts")
                .unwrap()
                .is_match("SRC/A.TEST.TS")
        );
    }

    #[test]
    fn budget_counts_utf16_units() {
        let items = vec![JsValue::Object({
            let mut object = JsObject::new();
            object.set("id", JsValue::from("a"));
            object.set("text", JsValue::String("😀".repeat(300).into()));
            object.set(
                "trigger",
                JsValue::Object({
                    let mut trigger = JsObject::new();
                    trigger.set("keyword", JsValue::from("改"));
                    trigger
                }),
            );
            object.set("status", JsValue::from("active"));
            object.set("confidence", JsValue::Number(0.9));
            object
        })];
        let context = RecallContext {
            text: "改".to_owned(),
            ..RecallContext::default()
        };
        let kept = match_guidelines(&items, &context);
        assert_eq!(kept.len(), 1);
        assert_eq!(recall_key(&kept), "a");
    }
}
