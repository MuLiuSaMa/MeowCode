//! JS 字符串语义的零碎部分：按 UTF-16 码元切片，与插件文件头的
//! `// @meowcode name:` / `// @meowcode description:` 解析。
//!
//! 头注释的正则（`loader.ts`）是
//! `^\s*//\s*@meowcode\s+<key>:\s*(.+)$`，`im` 标志：
//! - `^` 在每行开头（`\n` / `\r` / U+2028 / U+2029 之后）匹配；
//! - `\s*` 跨行（JS 的 `\s` 含换行），所以 `//` 前面只要全是空白就能接上锚点；
//! - `.+` 不匹配任何行终止符，`$` 落在行尾；
//! - `i` 让 `@meowcode` 与键名大小写不敏感。

use meow_store::js::{is_js_space, trim_js};

/// `text.slice(0, units)`：按 UTF-16 码元截断（代理对不会被拆开，超出的部分直接丢）。
pub fn slice_utf16(text: &str, units: usize) -> String {
    let mut used = 0;
    let mut out = String::with_capacity(text.len());
    for character in text.chars() {
        let next = used + character.len_utf16();
        if next > units {
            break;
        }
        out.push(character);
        used = next;
    }
    out
}

fn is_line_terminator(character: char) -> bool {
    matches!(character, '\n' | '\r' | '\u{2028}' | '\u{2029}')
}

fn skip_js_spaces(text: &str, index: usize) -> usize {
    for (offset, character) in text[index..].char_indices() {
        if !is_js_space(character) {
            return index + offset;
        }
    }
    text.len()
}

/// 前缀是否能让 `^\s*` 落到 `//` 上：`//` 之前要么全空白，要么最后一个非空白字符
/// 是行终止符。
fn can_anchor_before(head: &str, index: usize) -> bool {
    for character in head[..index].chars().rev() {
        if is_line_terminator(character) {
            return true;
        }
        if !is_js_space(character) {
            return false;
        }
    }
    true
}

fn ascii_ci_match(text: &str, index: usize, word: &str) -> bool {
    let Some(candidate) = text.get(index..index + word.len()) else {
        return false;
    };
    candidate.eq_ignore_ascii_case(word)
}

enum MetaMatch {
    /// 正则整体匹配，且捕获组 trim 后非空。
    Value(String),
    /// 正则匹配但值为空白（Node 的 `|| undefined`）。
    Empty,
    /// 不是这一条。
    Miss,
}

fn match_meta(head: &str, index: usize, key: &str) -> MetaMatch {
    let mut cursor = index + 2; // `//`
    cursor = skip_js_spaces(head, cursor);
    if !ascii_ci_match(head, cursor, "@meowcode") {
        return MetaMatch::Miss;
    }
    cursor += "@meowcode".len();
    let after_spaces = skip_js_spaces(head, cursor);
    if after_spaces == cursor {
        return MetaMatch::Miss; // `\s+` 至少一个
    }
    cursor = after_spaces;
    if !ascii_ci_match(head, cursor, key) {
        return MetaMatch::Miss;
    }
    cursor += key.len();
    if !head[cursor..].starts_with(':') {
        return MetaMatch::Miss;
    }
    cursor += 1;
    cursor = skip_js_spaces(head, cursor);
    let rest = &head[cursor..];
    let end = rest
        .char_indices()
        .find(|(_, character)| is_line_terminator(*character))
        .map(|(offset, _)| offset)
        .unwrap_or(rest.len());
    let captured = &rest[..end];
    if captured.is_empty() {
        return MetaMatch::Empty;
    }
    let value = trim_js(captured);
    if value.is_empty() {
        return MetaMatch::Empty;
    }
    MetaMatch::Value(slice_utf16(value, 200))
}

/// 在文件头里按 `pick(key)` 取一条 `// @meowcode <key>: ...`。
pub fn header_meta_pick(head: &str, key: &str) -> Option<String> {
    let mut from = 0;
    while let Some(offset) = head[from..].find("//") {
        let index = from + offset;
        if can_anchor_before(head, index) {
            match match_meta(head, index, key) {
                MetaMatch::Value(value) => return Some(value),
                MetaMatch::Empty => return None,
                MetaMatch::Miss => {}
            }
        }
        from = index + 2;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_the_first_matching_line_and_trims() {
        let head = "// @meowcode name: 字数统计\n// @meowcode description: 统计文本字数\nexport default () => {}";
        assert_eq!(header_meta_pick(head, "name").as_deref(), Some("字数统计"));
        assert_eq!(
            header_meta_pick(head, "description").as_deref(),
            Some("统计文本字数")
        );
    }

    #[test]
    fn anchors_after_line_terminators_and_is_case_insensitive() {
        assert_eq!(
            header_meta_pick("x\n  // @MEOWCODE NAME:  A  \n", "name").as_deref(),
            Some("A")
        );
        assert_eq!(
            header_meta_pick("\n\n  // @meowcode name: B", "name").as_deref(),
            Some("B")
        );
        assert_eq!(
            header_meta_pick("prefix // @meowcode name: C", "name"),
            None,
            "行中间出现 `//` 不满足 ^ 锚点"
        );
    }

    #[test]
    fn greedy_whitespace_can_cross_into_the_next_line() {
        assert_eq!(
            header_meta_pick("// @meowcode name:   \n// @meowcode name: later", "name").as_deref(),
            Some("// @meowcode name: later")
        );
        assert_eq!(header_meta_pick("// @meowcode name:   ", "name"), None);
    }

    #[test]
    fn trims_to_two_hundred_utf16_units() {
        let value = "a".repeat(250);
        let head = format!("// @meowcode name: {value}");
        assert_eq!(header_meta_pick(&head, "name").unwrap().len(), 200);
    }
}
