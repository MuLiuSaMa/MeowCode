//! `JS` 字符串语义的边界工具。
//!
//! `trim` / `toLowerCase` / UTF-16 长度这类口径在 [`meow_store::js`] 里已经对齐过，
//! 这里只补 workflow-runtime 用到的三个：按 UTF-16 码元截断、`clip`、`samePath`。

use meow_store::js::{to_lower_js, trim_js, utf16_len};

/// `String.prototype.slice(0, max)` 的前缀（按 UTF-16 码元计数）。
///
/// 边界正好切在代理对中间时，Node 会留下一个孤立高代理项（JSON 里是 `\ud83d`）；
/// Rust 的 `String` 不允许这种码元，这里丢掉它。只有 astral 字符恰好压在截断边界上
/// 才看得出差别，fixture 不覆盖这个退化输入。
pub fn truncate_utf16(text: &str, max: usize) -> String {
    if utf16_len(text) <= max {
        return text.to_owned();
    }
    let mut units = 0usize;
    let mut out = String::new();
    for character in text.chars() {
        let width = character.len_utf16();
        if units + width > max {
            break;
        }
        units += width;
        out.push(character);
    }
    out
}

/// `clip(text, max = 200)`：先 `trim()`，超长截断并加省略号。
pub fn clip(text: &str, max: usize) -> String {
    let trimmed = trim_js(text);
    if utf16_len(trimmed) > max {
        let mut out = truncate_utf16(trimmed, max);
        out.push('…');
        out
    } else {
        trimmed.to_owned()
    }
}

/// `samePath(a, b)`：反斜杠折成 `/`、去掉末尾的 `/`、不分平台地小写化后比较。
///
/// 与 `meow_store::js::same_path` 不同：这里**不做** `path.resolve`（Node 端也没做），
/// 相对路径保持相对。
pub fn same_path(left: &str, right: &str) -> bool {
    fn normalize(path: &str) -> String {
        let slashed = path.replace('\\', "/");
        let lowered = to_lower_js(&slashed);
        lowered.trim_end_matches('/').to_owned()
    }
    normalize(left) == normalize(right)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clip_counts_utf16_units_and_marks_truncation() {
        assert_eq!(clip("  hello  ", 10), "hello");
        assert_eq!(clip("abcdef", 3), "abc…");
        assert_eq!(clip("中文中文", 3), "中文中…");
        assert_eq!(clip("a\u{1F600}b", 2), "a…");
    }

    #[test]
    fn same_path_ignores_separators_case_and_trailing_slash() {
        assert!(same_path("src/Shared.ts", "src\\shared.ts\\"));
        assert!(same_path("src//", "src"));
        assert!(!same_path("src/a.ts", "src/b.ts"));
        assert!(!same_path("src/./a.ts", "src/a.ts"));
    }

    #[test]
    fn truncate_keeps_whole_characters() {
        assert_eq!(truncate_utf16("a\u{1F600}b", 3), "a\u{1F600}");
        assert_eq!(truncate_utf16("abc", 2), "ab");
    }
}
