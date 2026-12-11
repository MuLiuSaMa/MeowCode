//! `tool_search` 的实现（对齐 `src/agent/tools.ts` 的 `searchDynamicTools`）。
//!
//! 按关键词检索全部在册动态工具，命中的延迟工具提升回可见区。
//! 三个容易写错的点：
//! - `limit` 走 `Number(args.limit) || 5` 再夹到 `[1, 10]`：`0` / `NaN` / `null` / `""`
//!   都是假值 → 5；`2.7` **不取整**，最后 `slice(0, 2.7)` 才按 ToIntegerOrInfinity 截成 2；
//! - 打分只看「名字命中 +3 / 描述命中 +1」，同一条只取更高的一档（`else if`）；
//! - 排序是 deferred 优先 → 分数 → `localeCompare(name, "en")`，**不是**字节序。

use icu_collator::options::CollatorOptions;
use icu_collator::preferences::{CollationCaseFirst, CollationNumericOrdering};
use icu_collator::{Collator, CollatorPreferences};
use icu_locale_core::locale;
use serde_json::Value;

use crate::jsutil::{js_default_cmp, js_number_of, js_string_of};
use crate::registry::DynamicToolRegistry;
use crate::shape::tool_result;
use crate::tool_result::ToolResult;

/// `new Intl.Collator("en")` 的默认选项：`sensitivity: "variant"`（三级）、
/// `ignorePunctuation: false`、`numeric: false`、`caseFirst: "false"`（en 是小写在前）。
///
/// 返回类型交给 `Collator::try_new` 自己推（`icu_collator` 2.x 给的是借用型 `CollatorBorrowed`）。
fn en_collator_preferences() -> CollatorPreferences {
    let mut preferences = CollatorPreferences::from(&locale!("en"));
    preferences.case_first = Some(CollationCaseFirst::False);
    preferences.numeric_ordering = Some(CollationNumericOrdering::False);
    preferences
}

/// `query.toLowerCase().split(/[^a-z0-9_]+/).filter(Boolean)`。
///
/// 先小写再切：`K`（开尔文符号）会折成 `k` 进 token，`İ` 会折成 `i` + 组合点，
/// 组合点不是 `[a-z0-9_]` → 切分点。
fn query_tokens(query: &str) -> Vec<String> {
    let lowered = meow_store::js::to_lower_js(query);
    let mut tokens = Vec::new();
    let mut current = String::new();
    for c in lowered.chars() {
        if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' {
            current.push(c);
        } else if !current.is_empty() {
            tokens.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

struct Hit {
    name: String,
    score: i64,
    description: String,
    deferred: bool,
}

/// `searchDynamicTools(args)`。
pub fn search_dynamic_tools(registry: &mut DynamicToolRegistry, args: &Value) -> ToolResult {
    // `String(args.query ?? "")`：`null` 与 `undefined` 都是 nullish，落成空串。
    let query = match args.get("query").filter(|value| !value.is_null()) {
        Some(value) => js_string_of(Some(value)),
        None => String::new(),
    };
    let query = meow_store::js::trim_js(&query).to_owned();
    if query.is_empty() {
        return tool_result("tool_search requires a non-empty `query`.", false);
    }
    // `Number(args.limit) || 5`，再 `Math.min(Math.max(x, 1), 10)`。
    let raw_limit = js_number_of(args.get("limit"));
    let limit = meow_context::js::min(
        meow_context::js::max(
            if raw_limit.is_nan() || raw_limit == 0.0 {
                5.0
            } else {
                raw_limit
            },
            1.0,
        ),
        10.0,
    );
    let tokens = query_tokens(&query);
    if tokens.is_empty() {
        return tool_result("tool_search requires a non-empty `query`.", false);
    }

    let mut scored: Vec<Hit> = Vec::new();
    for name in registry.tool_names() {
        let Some(definition) = registry.definition_of(&name) else {
            continue;
        };
        let description = definition
            .get("function")
            .and_then(|function| function.get("description"))
            .filter(|value| !value.is_null())
            .cloned()
            .unwrap_or(Value::String(String::new()));
        let description = match description {
            Value::String(text) => text,
            other => js_string_of(Some(&other)),
        };
        let haystack_name = meow_store::js::to_lower_js(&name);
        let haystack_desc = meow_store::js::to_lower_js(&description);
        let mut score = 0i64;
        for token in &tokens {
            if haystack_name.contains(token.as_str()) {
                score += 3;
            } else if haystack_desc.contains(token.as_str()) {
                score += 1;
            }
        }
        if score > 0 {
            scored.push(Hit {
                deferred: registry.is_deferred(&name),
                name,
                score,
                description,
            });
        }
    }

    if scored.is_empty() {
        let mut all = registry.tool_names();
        all.sort_by(|left, right| js_default_cmp(left, right));
        let joined = if all.is_empty() {
            "(none)".to_owned()
        } else {
            all.join(", ")
        };
        return tool_result(
            &format!(
                "No registered tool matches \"{query}\". Registered tools: {joined}. Deferred tools are also listed above — try tool_search again with a keyword from their names."
            ),
            true,
        );
    }

    // deferred 优先展示（那是模型看不到的），同级再按分数、名字排序
    let collator = Collator::try_new(en_collator_preferences(), CollatorOptions::default())
        .expect("the baked en collator is always constructible");
    scored.sort_by(|left, right| {
        let by_deferred = (right.deferred as i32) - (left.deferred as i32);
        if by_deferred != 0 {
            return by_deferred.cmp(&0);
        }
        let by_score = right.score - left.score;
        if by_score != 0 {
            return by_score.cmp(&0);
        }
        collator.compare(&left.name, &right.name)
    });

    // `scored.slice(0, limit)`：limit 是小数时按 ToIntegerOrInfinity 截断。
    let take = meow_context::js::to_integer_or_infinity(limit)
        .max(0.0)
        .min(scored.len() as f64) as usize;
    let mut lines: Vec<String> = Vec::new();
    let mut promoted: Vec<String> = Vec::new();
    for hit in scored.into_iter().take(take) {
        if hit.deferred && registry.promote_dynamic_tool(&hit.name) {
            promoted.push(hit.name.clone());
        }
        lines.push(format!("- {}: {}", hit.name, hit.description));
    }
    let header = if promoted.is_empty() {
        "Top matches (already visible — call them directly):".to_owned()
    } else {
        format!(
            "Promoted for your next turn (schema will be in your tools list; call them from the next request): {}",
            promoted.join(", ")
        )
    };
    tool_result(&format!("{header}\n{}", lines.join("\n")), true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_split_on_everything_but_ascii_word_characters() {
        assert_eq!(query_tokens("alpha beta"), vec!["alpha", "beta"]);
        assert_eq!(query_tokens("alpha_beta"), vec!["alpha_beta"]);
        assert_eq!(query_tokens("!!!"), Vec::<String>::new());
        assert_eq!(query_tokens("中文"), Vec::<String>::new());
        assert_eq!(query_tokens("ALPHA"), vec!["alpha"]);
        // 开尔文符号小写后进 [a-z]
        assert_eq!(query_tokens("\u{212A}elvin"), vec!["kelvin"]);
        // İ → i + 组合点：组合点是切分点
        assert_eq!(query_tokens("\u{130}stanbul"), vec!["i", "stanbul"]);
    }
}
