//! `clipMcpText`：按句子裁剪一段说明文字，尽量保住信息量。
//!
//! 对齐 `src/plugins/mcp.ts` 的同名导出。预算单位是 **UTF-16 码元**（JS 的 `.length`），
//! 所以这里全程用 [`crate::js::utf16_len`] 而不是字符数或字节数。
//!
//! 策略（Node 原样）：
//! 1. 归一化：`\r\n` / `\r` → `\n`，三个以上换行压成两个，再 `trim()`；
//! 2. 整段在预算内 → 逐字返回（同一输入永远同一字节，缓存前缀才稳定）；
//! 3. 首句单独超限（`首句长度 + 2 > max`）→ 按词边界硬切，尾部补 ` …`；
//! 4. 否则首句必留 → 先抢「何时使用」类句子 → 剩余预算按原顺序补满 → 按原序拼回，
//!    拼完比原文短就补 ` …`。
//!
//! 句子切分复刻正则 `/(?<=[.!?。！？])\s+|\n+/`：位置 `i` 处若前一个字符是句末标点且当前是
//! 空白，就吃掉**整段**空白（`\s+` 贪婪）；否则遇到换行就吃掉整段换行。`filter(Boolean)`
//! 丢掉空串。

use crate::js::{
    is_js_whitespace, is_line_terminator, js_trim, js_trim_end, utf16_last_index_of, utf16_len,
    utf16_slice_from_zero,
};

/// `MCP_USAGE_HINT = /use (this|when)|call (this|when)|用于|当.{0,12}时|trigger/i`
fn has_usage_hint(sentence: &str) -> bool {
    let lower = sentence.to_lowercase();
    for needle in [
        "use this",
        "use when",
        "call this",
        "call when",
        "用于",
        "trigger",
    ] {
        if lower.contains(needle) {
            return true;
        }
    }
    // `当.{0,12}时`：`.` 不匹配行终止符
    let chars: Vec<char> = sentence.chars().collect();
    for (start, ch) in chars.iter().enumerate() {
        if *ch != '当' {
            continue;
        }
        for (skipped, probe) in chars.iter().skip(start + 1).enumerate() {
            if *probe == '时' {
                return true;
            }
            if is_line_terminator(*probe) || skipped == 12 {
                break;
            }
        }
    }
    false
}

/// 句末标点（正则的 lookbehind 集合）。
fn is_sentence_end(ch: char) -> bool {
    matches!(ch, '.' | '!' | '?' | '。' | '！' | '？')
}

/// 复刻 `normalized.split(/(?<=[.!?。！？])\s+|\n+/).filter(Boolean)`。
fn split_sentences(normalized: &str) -> Vec<String> {
    let chars: Vec<char> = normalized.chars().collect();
    let mut pieces: Vec<String> = Vec::new();
    let mut start = 0;
    let mut index = 0;
    while index < chars.len() {
        let after_punctuation = index > 0 && is_sentence_end(chars[index - 1]);
        if after_punctuation && is_js_whitespace(chars[index]) {
            let mut end = index;
            while end < chars.len() && is_js_whitespace(chars[end]) {
                end += 1;
            }
            pieces.push(chars[start..index].iter().collect());
            start = end;
            index = end;
            continue;
        }
        if chars[index] == '\n' {
            let mut end = index;
            while end < chars.len() && chars[end] == '\n' {
                end += 1;
            }
            pieces.push(chars[start..index].iter().collect());
            start = end;
            index = end;
            continue;
        }
        index += 1;
    }
    pieces.push(chars[start..].iter().collect());
    pieces
        .into_iter()
        .filter(|piece| !piece.is_empty())
        .collect()
}

/// `text.replace(/\r\n?/g, "\n").replace(/\n{3,}/g, "\n\n").trim()`
pub fn normalize_mcp_text(text: &str) -> String {
    let mut collapsed = String::with_capacity(text.len());
    let chars: Vec<char> = text.chars().collect();
    let mut index = 0;
    while index < chars.len() {
        if chars[index] == '\r' {
            collapsed.push('\n');
            // `\r\n?`：`\r\n` 合成一个 `\n`
            if chars.get(index + 1) == Some(&'\n') {
                index += 2;
            } else {
                index += 1;
            }
            continue;
        }
        collapsed.push(chars[index]);
        index += 1;
    }

    let mut out = String::with_capacity(collapsed.len());
    let mut newline_run = 0;
    for ch in collapsed.chars() {
        if ch == '\n' {
            newline_run += 1;
            if newline_run <= 2 {
                out.push('\n');
            }
            continue;
        }
        newline_run = 0;
        out.push(ch);
    }
    js_trim(&out).to_owned()
}

/// `clipMcpText(text, max)`。
pub fn clip_mcp_text(text: &str, max: usize) -> String {
    let normalized = normalize_mcp_text(text);
    let normalized_len = utf16_len(&normalized);
    if normalized_len <= max {
        return normalized;
    }
    let sentences = split_sentences(&normalized);
    let Some(first) = sentences.first() else {
        return String::new();
    };

    // 首句单独超限：按词边界硬切，尾部补「 …」（注意是两字符：空格 + U+2026）
    if utf16_len(first) + 2 > max {
        let head = utf16_slice_from_zero(first, max as isize - 2);
        let cut = utf16_last_index_of(&head, " ");
        let kept = if cut as f64 > max as f64 * 0.6 {
            utf16_slice_from_zero(&head, cut)
        } else {
            head
        };
        return format!("{} …", js_trim_end(&kept));
    }

    let mut picked: Vec<usize> = Vec::new();
    let mut length = 0usize;
    let take = |index: usize, picked: &mut Vec<usize>, length: &mut usize| -> bool {
        let cost = utf16_len(&sentences[index]) + usize::from(!picked.is_empty());
        if *length + cost > max {
            return false;
        }
        picked.push(index);
        *length += cost;
        true
    };

    take(0, &mut picked, &mut length);
    for (index, sentence) in sentences.iter().enumerate().skip(1) {
        if has_usage_hint(sentence) {
            take(index, &mut picked, &mut length);
        }
    }
    for (index, _) in sentences.iter().enumerate().skip(1) {
        if !picked.contains(&index) {
            take(index, &mut picked, &mut length);
        }
    }

    picked.sort_unstable();
    let joined = picked
        .iter()
        .map(|index| sentences[*index].as_str())
        .collect::<Vec<_>>()
        .join(" ");
    if utf16_len(&joined) < normalized_len {
        format!("{joined} …")
    } else {
        joined
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_text_is_returned_verbatim() {
        assert_eq!(clip_mcp_text("  hello  ", 240), "hello");
        assert_eq!(clip_mcp_text("a\r\nb", 240), "a\nb");
        assert_eq!(clip_mcp_text("a\n\n\n\nb", 240), "a\n\nb");
    }

    #[test]
    fn first_sentence_and_usage_hint_survive_the_budget() {
        let description = [
            "Create an issue in the tracker with a title and body.",
            "This paragraph is pure marketing filler about how great the product is and how much time it saves teams.",
            "Use this when you need to file a bug or a feature request from the agent.",
            "Another long paragraph that should not survive the budget at all because it is just noise.",
        ]
        .join(" ");
        let clipped = clip_mcp_text(&description, 240);
        assert!(clipped.contains("Create an issue in the tracker"));
        assert!(clipped.contains("Use this when"));
        assert!(utf16_len(&clipped) <= 242);
        assert!(clipped.ends_with('…'));
    }

    #[test]
    fn a_single_oversized_sentence_is_hard_cut_on_a_word_boundary() {
        let clipped = clip_mcp_text(&"word ".repeat(200), 40);
        assert!(clipped.ends_with(" …"));
        assert!(utf16_len(&clipped) <= 42);
        // 词边界：不应以半个单词结尾
        assert!(!clipped.trim_end_matches(" …").ends_with("wor"));
    }

    #[test]
    fn splitting_follows_the_lookbehind_regex() {
        assert_eq!(
            split_sentences("A. B! C? D。E"),
            vec!["A.", "B!", "C?", "D。E"]
        );
        // 标点后的换行整段被 `\s+` 吃掉
        assert_eq!(split_sentences("A.\n\n B"), vec!["A.", "B"]);
        // 没有标点的换行按 `\n+` 切
        assert_eq!(split_sentences("A\n\nB"), vec!["A", "B"]);
        // 空串被 filter(Boolean) 丢掉
        assert_eq!(split_sentences("\n\nA"), vec!["A"]);
    }

    #[test]
    fn usage_hint_matches_the_alternatives() {
        assert!(has_usage_hint("Use this when you need it"));
        assert!(has_usage_hint("call WHEN needed"));
        assert!(has_usage_hint("用于查询"));
        assert!(has_usage_hint("当你想查天气时"));
        assert!(has_usage_hint("TRIGGER on push"));
        assert!(!has_usage_hint("nothing special here"));
        // `.{0,12}`：超过 12 个字符就接不上「时」
        assert!(!has_usage_hint(&format!("当{}时", "x".repeat(13))));
    }

    #[test]
    fn budget_counts_utf16_code_units() {
        // 120 个汉字 = 120 码元；再加 2 个 emoji（各 2 码元）= 124 > 120
        let text = format!("{}{}", "汉".repeat(120), "🐱🐱");
        let clipped = clip_mcp_text(&text, 120);
        assert!(utf16_len(&clipped) <= 122);
    }
}
