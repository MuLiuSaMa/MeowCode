//! 工具输出的 token 预算裁剪（对齐 `src/agent/tool-budget.ts`）。
//!
//! 统计口径与 `context.estimateTokens` 一致：CJK 1 字 ≈ 1 token，其余 4 字符 ≈ 1 token；
//! 遍历按 UTF-16 码元，surrogate pair 不劈开。预算与累计都用 f64（0.25 累加在二进制里精确，
//! 但比较与 NaN 传播必须跟 JS 一致）。

use crate::js::{max, min, number_to_string};

/// `CJK_RANGES`：码元落在任一区间内算 1 token。
const CJK_RANGES: [(u16, u16); 7] = [
    (0x1100, 0x11ff),
    (0x3000, 0x30ff),
    (0x3400, 0x4dbf),
    (0x4e00, 0x9fff),
    (0xac00, 0xd7af),
    (0xf900, 0xfaff),
    (0xff00, 0xffef),
];

fn is_cjk_unit(code: u16) -> bool {
    CJK_RANGES
        .iter()
        .any(|(start, end)| code >= *start && code <= *end)
}

fn is_low_surrogate(code: u16) -> bool {
    (0xdc00..=0xdfff).contains(&code)
}

fn cost(code: u16) -> f64 {
    if is_cjk_unit(code) { 1.0 } else { 0.25 }
}

fn units(text: &str) -> Vec<u16> {
    text.encode_utf16().collect()
}

/// 前缀最多保留多少码元；预算非正回 0。`budget` 为 NaN 时（Node 的比较全为 false）一路吃到尾。
fn head_index_by_tokens(units: &[u16], budget: f64) -> usize {
    if budget <= 0.0 {
        return 0;
    }
    let mut used = 0.0;
    let mut index = 0;
    while index < units.len() {
        let step = cost(units[index]);
        if used + step > budget {
            break;
        }
        used += step;
        index += 1;
    }
    // 下一个码元是低代理 → 上一格的高代理已经收进来，会把 pair 劈开：退一格
    if index > 0 && index < units.len() && is_low_surrogate(units[index]) {
        index -= 1;
    }
    index
}

/// 后缀从哪个码元开始；预算非正回全长。
fn tail_index_by_tokens(units: &[u16], budget: f64) -> usize {
    if budget <= 0.0 {
        return units.len();
    }
    let mut used = 0.0;
    let mut index = units.len();
    while index > 0 {
        let step = cost(units[index - 1]);
        if used + step > budget {
            break;
        }
        used += step;
        index -= 1;
    }
    if index > 0 && index < units.len() && is_low_surrogate(units[index]) {
        index -= 1;
    }
    index
}

fn approx_tokens(units: &[u16]) -> f64 {
    units.iter().map(|code| cost(*code)).sum()
}

fn from_units(units: &[u16]) -> String {
    String::from_utf16_lossy(units)
}

/// 只取前缀，不追加省略标记。
pub fn slice_head_to_tokens(text: &str, max_tokens: f64) -> String {
    let units = units(text);
    let index = head_index_by_tokens(&units, max_tokens);
    from_units(&units[..index])
}

/// 只取后缀，不追加省略标记。
pub fn slice_tail_to_tokens(text: &str, max_tokens: f64) -> String {
    let units = units(text);
    let index = tail_index_by_tokens(&units, max_tokens);
    from_units(&units[index..])
}

/// `TokenTruncation`：`originalTokens` / `omittedTokens` 是估算值，可能是小数。
#[derive(Debug, Clone, PartialEq)]
pub struct TokenTruncation {
    pub text: String,
    pub truncated: bool,
    pub original_tokens: f64,
    pub omitted_tokens: f64,
}

/// 头尾各留一部分，中间用省略标记连接。`head_ratio` 缺省 0.5；0 = 只留尾，1 = 只留头。
///
/// `note` 缺省时用 Node 的默认文案（数字按 JS 的 `String(number)` 写）。
pub fn truncate_to_tokens(
    text: &str,
    max_tokens: f64,
    head_ratio: Option<f64>,
    note: Option<&dyn Fn(f64, f64) -> String>,
) -> TokenTruncation {
    let units = units(text);
    let total = approx_tokens(&units);
    if total <= max_tokens {
        return TokenTruncation {
            text: text.to_owned(),
            truncated: false,
            original_tokens: total,
            omitted_tokens: 0.0,
        };
    }

    let ratio = min(1.0, max(0.0, head_ratio.unwrap_or(0.5)));
    // 给省略标记留 8% 余量，避免截完仍超预算
    let content_budget = max(0.0, max_tokens - max(8.0, (max_tokens * 0.08).ceil()));
    let head_budget = (content_budget * ratio).floor();
    let tail_budget = content_budget - head_budget;
    let head_end = head_index_by_tokens(&units, head_budget);
    let tail_start = tail_index_by_tokens(&units, tail_budget);
    let head = &units[..head_end];
    let tail = &units[tail_start..];
    let omitted = max(
        1.0,
        js_round(total - approx_tokens(head) - approx_tokens(tail)),
    );
    let note_text = match note {
        Some(note) => note(omitted, total),
        None => format!(
            "... [truncated {} of {} tokens]",
            number_to_string(omitted),
            number_to_string(total)
        ),
    };
    TokenTruncation {
        text: format!("{}\n{note_text}\n{}", from_units(head), from_units(tail)),
        truncated: true,
        original_tokens: total,
        omitted_tokens: omitted,
    }
}

/// `Math.round`：一半向 +∞ 取整（`Math.round(-2.5) === -2`）。
fn js_round(value: f64) -> f64 {
    (value + 0.5).floor()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cjk_costs_one_token_and_ascii_a_quarter() {
        assert_eq!(approx_tokens(&units("中文")), 2.0);
        assert_eq!(approx_tokens(&units("abcd")), 1.0);
        assert_eq!(approx_tokens(&units("")), 0.0);
    }

    #[test]
    fn head_and_tail_never_split_a_surrogate_pair() {
        let text = "a😀b";
        // 😀 = 一对代理；预算刚好卡在 pair 中间时退一格（Node 实测：0.5 → 只留 "a"，尾留 "😀b"）
        assert_eq!(slice_head_to_tokens(text, 0.5), "a");
        assert_eq!(slice_tail_to_tokens(text, 0.5), "😀b");
        // 预算够吃下全部四个码元时两端都是整串
        assert_eq!(slice_head_to_tokens(text, 1.25), "a😀b");
        assert_eq!(slice_tail_to_tokens(text, 1.25), "a😀b");
    }

    #[test]
    fn non_positive_budget_behaves_like_node() {
        // Node：head 预算非正回 0（空串）；tail 回 text.length（slice 出来也是空串）
        assert_eq!(slice_head_to_tokens("abc", 0.0), "");
        assert_eq!(slice_tail_to_tokens("abc", 0.0), "");
        assert_eq!(slice_head_to_tokens("abc", -1.0), "");
        assert_eq!(slice_tail_to_tokens("abc", -1.0), "");
    }

    #[test]
    fn truncation_reports_original_and_omitted_tokens() {
        let long = "x".repeat(400);
        let result = truncate_to_tokens(&long, 10.0, None, None);
        assert!(result.truncated);
        assert_eq!(result.original_tokens, 100.0);
        assert!(result.omitted_tokens >= 1.0);
        assert!(result.text.contains("... [truncated "));

        let short = truncate_to_tokens("abc", 100.0, None, None);
        assert!(!short.truncated);
        assert_eq!(short.text, "abc");
        assert_eq!(short.omitted_tokens, 0.0);
    }

    #[test]
    fn head_ratio_extremes_keep_only_one_side() {
        let long = "y".repeat(400);
        let head_only = truncate_to_tokens(&long, 20.0, Some(1.0), None);
        let tail_only = truncate_to_tokens(&long, 20.0, Some(0.0), None);
        assert!(head_only.text.starts_with("y"));
        assert!(tail_only.text.ends_with("y"));
        assert_ne!(head_only.text, tail_only.text);
    }

    #[test]
    fn js_round_matches_math_round() {
        assert_eq!(js_round(2.5), 3.0);
        assert_eq!(js_round(-2.5), -2.0);
        assert_eq!(js_round(-2.6), -3.0);
        assert_eq!(js_round(2.49), 2.0);
    }
}
