//! 思考预算（↔ `src/agent/thinking-budget.ts`）。
//!
//! 三件事收在一份实现里：档位 → 预算的映射、显式 `thinkingBudget` 覆盖档位、与
//! `max_tokens` 的钳制（Anthropic 硬约束：`1024 <= budget < max_tokens`）。
//!
//! 「不下发」比「发一个非法值」好：不满足约束时返回 `None`，服务端用自己的默认思考策略，
//! 而不是直接 400 把整个回合打掉。所以 `None` 不是「算错了」，是一等公民。
//!
//! 入参刻意收 `&Value`：JS 里 `typeof explicit === "number"` 与 `Number.isFinite` 是
//! **类型检查**，`explicit: "5000"` 必须走档位而不是被 `Number()` 折成 5000。用强类型
//! 参数会把这条语义挪到调用方，契约测试就锁不住了。

use serde_json::Value;

use meow_context::js;

/// 档位 → `budget_tokens`（省 token 优先，不抬高默认值）。
///
/// 顺序与 Node 的对象字面量一致：契约里录的是对象文本，键序也是被锁住的一部分。
pub const THINKING_BUDGET_BY_EFFORT: &[(&str, f64)] = &[
    ("minimal", 1024.0),
    ("low", 1024.0),
    ("medium", 2048.0),
    ("high", 4096.0),
    ("xhigh", 8192.0),
    ("max", 16384.0),
];

pub const MIN_THINKING_BUDGET: f64 = 1024.0;
/// Anthropic 当前上限 32k；再高的值一律按 128k 兜底裁剪，避免把非法值发出去。
pub const MAX_THINKING_BUDGET: f64 = 131_072.0;

/// 未知档位（自定义 reasoningLevels）的兜底预算：与 medium 同档，
/// 不为一个没听说过的名字付 max 级别的思考费。
const UNKNOWN_EFFORT_BUDGET: f64 = 2048.0;
/// 不给 maxTokens 时的假定值（与 provider 默认 8192 对齐）。
const DEFAULT_MAX_TOKENS: f64 = 8192.0;
/// 输出预留：thinking 之外还要留同样多的空间给正文与工具参数，
/// 否则 max_tokens 会被思考吃光，模型只能吐出半截工具调用。
const OUTPUT_RESERVE_TOKENS: f64 = 1024.0;

/// 档位查表；不认识的名字返回 `None`（由调用方决定兜底值）。
pub fn effort_budget(effort: &str) -> Option<f64> {
    THINKING_BUDGET_BY_EFFORT
        .iter()
        .find(|(name, _)| *name == effort)
        .map(|(_, budget)| *budget)
}

/// `input.effort ? map[effort] ?? UNKNOWN : undefined`。
///
/// 真值判断按 JS：空串 / 0 / null 都是「没给档位」，而 `"ultra"` 这类没听说过的名字
/// 按 UNKNOWN 兜底 —— 与 `Number` 强转无关，所以这里对非字符串输入也用 `truthy` 判。
fn effort_wanted(effort: Option<&Value>) -> Option<f64> {
    let effort = effort?;
    if !js::truthy(effort) {
        return None;
    }
    let known = effort.as_str().and_then(effort_budget);
    Some(known.unwrap_or(UNKNOWN_EFFORT_BUDGET))
}

/// 计算实际下发的 thinking budget（↔ `resolveThinkingBudget`）。
///
/// 返回 `None` = 本次请求不要 thinking：
/// - 既没有档位也没有显式预算；
/// - `max_tokens` 太小（`maxTokens - 1024 < 1024`，即 `maxTokens < 2048`），
///   放不下一个合法预算 + 正文预留。
pub fn resolve_thinking_budget(input: &Value) -> Option<f64> {
    resolve_budget_fields(
        input.get("effort"),
        input.get("explicit"),
        input.get("maxTokens"),
    )
}

/// `resolveThinkingBudget` 的字段版：策略层已经算好最终档位，不再回填一个对象。
fn resolve_budget_fields(
    effort: Option<&Value>,
    explicit_value: Option<&Value>,
    max_tokens_value: Option<&Value>,
) -> Option<f64> {
    let explicit = match explicit_value {
        Some(Value::Number(number)) => {
            let value = number.as_f64().unwrap_or(f64::NAN);
            if value.is_finite() && value > 0.0 {
                Some(value.floor())
            } else {
                effort_wanted(effort)
            }
        }
        // `typeof explicit === "number"` 不成立：一律回落到档位。
        _ => effort_wanted(effort),
    };
    let wanted = explicit?;

    let max_tokens = match max_tokens_value {
        Some(Value::Number(number)) => {
            let value = number.as_f64().unwrap_or(f64::NAN);
            if value.is_finite() && value > 0.0 {
                value.floor()
            } else {
                DEFAULT_MAX_TOKENS
            }
        }
        _ => DEFAULT_MAX_TOKENS,
    };
    // budget 必须给正文留位置：maxTokens=2048 时只能给 1024（而不是 2047），
    // maxTokens=1500 时连一个合法预算都放不下 —— 直接不下发。
    let room = max_tokens - OUTPUT_RESERVE_TOKENS;
    if room < MIN_THINKING_BUDGET {
        return None;
    }
    let upper = js::min(MAX_THINKING_BUDGET, room);
    Some(js::max(MIN_THINKING_BUDGET, js::min(wanted, upper)))
}

/// 按 modes 升一档（仅复杂度信号使用）。显式预算不参与升档：
/// 用户手填的数字是精确意图，不该被模式悄悄改掉。
///
/// `steps` 保持 `f64`：JS 里 `levels[index + 1.5]` 是 `undefined`（数组下标必须整数），
/// 用 `usize` 参数会把这条语义抹掉、悄悄给出一个合法档位。
pub fn boost_effort(effort: Option<&str>, levels: Option<&[String]>, steps: f64) -> Option<String> {
    let effort = effort?;
    // `!effort`：空串是 falsy，原样返回（调用方随后会把它当成「没有档位」丢掉）。
    if effort.is_empty() {
        return Some(effort.to_owned());
    }
    let Some(levels) = levels.filter(|levels| !levels.is_empty()) else {
        return Some(effort.to_owned());
    };
    if steps <= 0.0 {
        return Some(effort.to_owned());
    }
    let Some(index) = levels.iter().position(|level| level == effort) else {
        return Some(effort.to_owned());
    };
    let target = js::min(levels.len() as f64 - 1.0, index as f64 + steps);
    // 非整数下标在 JS 里取到 undefined；Infinity 被上面的 min 收敛到末档。
    if target.fract() != 0.0 {
        return None;
    }
    levels.get(target as usize).cloned()
}

/// 模式档位的「地板」：plan/goal 只把低于推荐值的抬上来，不往上顶。
///
/// 对齐 Codex 的 plan preset：进入计划模式是换工作方式，不是加码思考。档位表里没有
/// floor 的模型（DeepSeek / GLM 只认 low/high/max）原样返回：硬抬到 high 等于把
/// 「别加码」变成「加码」，比不动更糟。
pub fn floor_effort(
    effort: Option<&str>,
    levels: Option<&[String]>,
    floor: Option<&str>,
) -> Option<String> {
    let effort = effort?;
    if effort.is_empty() {
        return Some(effort.to_owned());
    }
    let Some(levels) = levels.filter(|levels| !levels.is_empty()) else {
        return Some(effort.to_owned());
    };
    let floor = floor.unwrap_or("medium");
    let (Some(index), Some(floor_index)) = (
        levels.iter().position(|level| level == effort),
        levels.iter().position(|level| level == floor),
    ) else {
        return Some(effort.to_owned());
    };
    if index < floor_index {
        return Some(floor.to_owned());
    }
    Some(effort.to_owned())
}

/// 复杂度事实：runtime 每回合按**已经发生过的事**填，不用「一句话分类」。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ThinkingComplexity {
    /// 本轮治理门禁数（同一 lane 上最多几条门禁）
    pub gates: Option<f64>,
    /// 本回合已派发的子 Agent 数
    pub subagents: Option<f64>,
    /// 治理档 T0/T1/T2
    pub tier: Option<String>,
    /// 本回合连续工具/验证失败次数
    pub recent_failures: Option<f64>,
}

impl ThinkingComplexity {
    pub fn from_value(value: &Value) -> Self {
        let Some(object) = value.as_object() else {
            // 非对象在 JS 里读属性一律 undefined，等价于「什么都没发生过」。
            return Self::default();
        };
        Self {
            gates: numeric_field(object.get("gates")),
            subagents: numeric_field(object.get("subagents")),
            tier: object
                .get("tier")
                .and_then(Value::as_str)
                .map(str::to_owned),
            recent_failures: numeric_field(object.get("recentFailures")),
        }
    }
}

/// `x ?? 0` 之后参与 `>=` 比较：JS 的比较会做数值转换，所以这里也走 `to_number`。
fn numeric_field(value: Option<&Value>) -> Option<f64> {
    match value {
        None | Some(Value::Null) => None,
        Some(value) => Some(js::to_number(value)),
    }
}

/// 单项阈值：过了才加一档，避免「什么都算复杂」等于什么都没调。
const COMPLEXITY_RULES: (f64, f64, f64) = (4.0, 2.0, 2.0);
/// 最多升两档：再往上就是 max，cost 会翻倍而收益递减。
const MAX_COMPLEXITY_STEPS: f64 = 2.0;

/// 复杂度 → 升档步数。纯函数，可单测。
///
/// 为什么不用「一句话分类」：分类结果本身不稳定，且换档会改请求参数
/// （`reasoning_effort` / `budget_tokens` 不进前缀，但会改服务端的推理行为），
/// 用**已经发生过的事实**（门禁数、子 Agent 数、T2、失败次数）更可解释。
pub fn complexity_boost_steps(complexity: Option<&ThinkingComplexity>) -> f64 {
    let Some(complexity) = complexity else {
        return 0.0;
    };
    let mut steps = 0.0;
    if complexity.gates.unwrap_or(0.0) >= COMPLEXITY_RULES.0 {
        steps += 1.0;
    }
    if complexity.subagents.unwrap_or(0.0) >= COMPLEXITY_RULES.1 {
        steps += 1.0;
    }
    if complexity.tier.as_deref() == Some("T2") {
        steps += 1.0;
    }
    if complexity.recent_failures.unwrap_or(0.0) >= COMPLEXITY_RULES.2 {
        steps += 1.0;
    }
    js::min(steps, MAX_COMPLEXITY_STEPS)
}

/// 请求级思考策略：显式预算 > 复杂度升档 > 模式地板 > 用户档位。
///
/// runtime 用它算最终档位，协议层只消费最终值。返回值刻意用 `Value`：两个键都可能缺席
/// （`{...(effort ? {effort} : {}), ...(budget !== undefined ? {budget} : {})}`），
/// 用结构体加两个 `Option` 再序列化，键序与「缺席」的语义要多写一遍。
pub fn resolve_thinking_policy(input: &Value) -> Value {
    let effort = input
        .get("effort")
        .and_then(Value::as_str)
        .map(str::to_owned);
    // `input.explicit !== undefined`：注意是「有没有给」，不是「能不能用」。
    // `explicit: null` 也会抑制升档，然后由预算计算回落档位。
    let explicit_present = input.get("explicit").is_some();
    let levels: Option<Vec<String>> =
        input
            .get("reasoningLevels")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            });
    let boost = input.get("boost").is_some_and(js::truthy);
    let complexity = input.get("complexity").map(ThinkingComplexity::from_value);

    // 显式预算不参与升档：用户手填的数字是精确意图。
    let boosted = if explicit_present {
        effort.clone()
    } else {
        boost_effort(
            effort.as_deref(),
            levels.as_deref(),
            complexity_boost_steps(complexity.as_ref()),
        )
    };
    // 复杂度先升档，模式地板只兜底不叠加 —— 两者相加会把「plan + 4 条门禁」推到顶。
    let effort = if explicit_present || !boost {
        boosted
    } else {
        floor_effort(boosted.as_deref(), levels.as_deref(), None)
    };

    // 最终档位再走一次预算计算：显式预算优先，其次档位。
    let effort_value = effort.as_ref().map(|effort| Value::String(effort.clone()));
    let budget = resolve_budget_fields(
        effort_value.as_ref(),
        input.get("explicit"),
        input.get("maxTokens"),
    );

    let mut entries: Vec<(&str, Value)> = Vec::new();
    if let Some(effort) = effort.filter(|effort| !effort.is_empty()) {
        entries.push(("effort", Value::String(effort)));
    }
    if let Some(budget) = budget {
        entries.push(("budget", js::number_value(budget)));
    }
    js::object(entries)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn unknown_effort_falls_back_to_the_medium_budget() {
        assert_eq!(
            resolve_thinking_budget(&json!({"effort": "ultra"})),
            Some(2048.0)
        );
        assert_eq!(resolve_thinking_budget(&json!({"effort": ""})), None);
    }

    #[test]
    fn a_tiny_max_tokens_suppresses_thinking_entirely() {
        assert_eq!(
            resolve_thinking_budget(&json!({"effort": "low", "maxTokens": 2047})),
            None
        );
        assert_eq!(
            resolve_thinking_budget(&json!({"effort": "low", "maxTokens": 2048})),
            Some(1024.0)
        );
    }

    #[test]
    fn explicit_wins_over_effort_and_is_floored() {
        assert_eq!(
            resolve_thinking_budget(&json!({"effort": "xhigh", "explicit": 2000.9})),
            Some(2000.0)
        );
        // 字符串不是 number：按档位走。
        assert_eq!(
            resolve_thinking_budget(&json!({"effort": "low", "explicit": "5000"})),
            Some(1024.0)
        );
    }

    #[test]
    fn fractional_steps_produce_no_level() {
        let levels = vec!["low".to_owned(), "medium".to_owned(), "high".to_owned()];
        assert_eq!(boost_effort(Some("low"), Some(&levels), 1.5), None);
        assert_eq!(
            boost_effort(Some("low"), Some(&levels), 9.0).as_deref(),
            Some("high")
        );
        assert_eq!(
            floor_effort(Some("low"), Some(&levels), None).as_deref(),
            Some("medium")
        );
    }

    #[test]
    fn complexity_steps_cap_at_two() {
        let complexity = ThinkingComplexity::from_value(&json!({
            "gates": 4, "subagents": 2, "tier": "T2", "recentFailures": 2
        }));
        assert_eq!(complexity_boost_steps(Some(&complexity)), 2.0);
        assert_eq!(complexity_boost_steps(None), 0.0);
    }
}
