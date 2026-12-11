//! JS 字符串语义的小工具：`trim`、`\s`、UTF-16 切片、`/i` 规范化、`\b` 词边界，
//! 以及一个「字面量交替 + 可选词边界」的匹配器（`denial.ts` 的四条正则全是这个形状）。
//!
//! 不用 regex crate 是因为这里要的是**逐字节对齐 Node 的判定**，而不是「语义相近」：
//! `/i` 的 Canonicalize、`\b` 只认 ASCII 词字符、`String.prototype.slice` 按 UTF-16 码元
//! 切——三条都是 Rust 正则/切片默认做不到的。

/// JS 的 WhiteSpace + LineTerminator 集合（`String.prototype.trim` 与正则 `\s` 共用）。
/// 注意包含 U+FEFF：Rust 的 `char::is_whitespace` 不认它。
pub fn is_js_space(ch: char) -> bool {
    matches!(
        ch,
        '\u{0009}'
            | '\u{000A}'
            | '\u{000B}'
            | '\u{000C}'
            | '\u{000D}'
            | '\u{0020}'
            | '\u{00A0}'
            | '\u{1680}'
            | '\u{2000}'
            ..='\u{200A}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202F}'
                | '\u{205F}'
                | '\u{3000}'
                | '\u{FEFF}'
    )
}

/// `String.prototype.trim()`
pub fn js_trim(value: &str) -> &str {
    value.trim_matches(is_js_space)
}

/// `String.prototype.slice(0, end)`：按 UTF-16 码元切，**允许切在代理对中间**。
///
/// Node 切到一半会留下孤立代理（`JSON.stringify` 把它转义成 `\udXXX`），
/// Rust 的 `String` 装不下，所以这里返回原始 UTF-16 码元序列——契约按码元逐个比，
/// 才是真正的逐字节等价。展示给模型时再用 `utf16_to_string` 还原。
pub fn slice_utf16_units(value: &str, end: usize) -> Vec<u16> {
    let mut units: Vec<u16> = Vec::new();
    for ch in value.chars() {
        if units.len() >= end {
            break;
        }
        let mut encoded = [0u16; 2];
        for unit in ch.encode_utf16(&mut encoded) {
            if units.len() >= end {
                break;
            }
            units.push(*unit);
        }
    }
    units
}

/// `String.prototype.slice(0, end)` 的 lossy 版本（展示 / 日志用）。
pub fn slice_utf16(value: &str, end: usize) -> String {
    utf16_to_string(&slice_utf16_units(value, end))
}

/// UTF-16 码元 → Rust `String`（孤立代理替换成 U+FFFD）。
pub fn utf16_to_string(units: &[u16]) -> String {
    String::from_utf16_lossy(units)
}

/// 这串码元里有没有孤立代理（有的话 JSON 文本表示与 `String` 不等价）。
pub fn has_lone_surrogate(units: &[u16]) -> bool {
    let mut index = 0usize;
    while index < units.len() {
        let unit = units[index];
        if (0xd800..=0xdbff).contains(&unit) {
            match units.get(index + 1) {
                Some(next) if (0xdc00..=0xdfff).contains(next) => {
                    index += 2;
                    continue;
                }
                _ => return true,
            }
        }
        if (0xdc00..=0xdfff).contains(&unit) {
            return true;
        }
        index += 1;
    }
    false
}

/// `/i`（非 Unicode 模式）的 Canonicalize：单字符 `toUpperCase`，
/// 且非 ASCII 字符永远不会折叠成 ASCII。
pub fn js_canon(ch: char) -> char {
    let mut upper = ch.to_uppercase();
    let (first, second) = (upper.next(), upper.next());
    match (first, second) {
        (Some(mapped), None) => {
            if (ch as u32) >= 128 && (mapped as u32) < 128 {
                ch
            } else {
                mapped
            }
        }
        _ => ch,
    }
}

/// `\w`：非 Unicode 模式下只有 ASCII 字母数字与下划线。
fn is_word_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_'
}

/// 一条字面量项；`word_start` / `word_end` 表示两侧带 `\b`。
#[derive(Debug, Clone)]
pub struct Term {
    text: Vec<char>,
    word_start: bool,
    word_end: bool,
}

impl Term {
    pub fn new(text: &str, word_start: bool, word_end: bool) -> Self {
        Self {
            text: text.chars().collect(),
            word_start,
            word_end,
        }
    }
}

/// `/(a|b|\bc\b)/i` 形状的匹配器。
#[derive(Debug, Clone)]
pub struct AltPattern {
    terms: Vec<Term>,
}

impl AltPattern {
    pub fn new(terms: Vec<Term>) -> Self {
        Self { terms }
    }

    /// `pattern.test(text)`
    pub fn test(&self, text: &str) -> bool {
        self.find(text).is_some()
    }

    /// 返回首个匹配项的字符区间；`None` = 不匹配。
    pub fn find(&self, text: &str) -> Option<(usize, usize)> {
        let chars: Vec<char> = text.chars().collect();
        for start in 0..=chars.len() {
            for term in &self.terms {
                let end = start + term.text.len();
                if end > chars.len() {
                    continue;
                }
                if term.word_start && !boundary_at(&chars, start) {
                    continue;
                }
                if term.word_end && !boundary_at(&chars, end) {
                    continue;
                }
                if !term
                    .text
                    .iter()
                    .zip(&chars[start..end])
                    .all(|(pattern, input)| js_canon(*pattern) == js_canon(*input))
                {
                    continue;
                }
                return Some((start, end));
            }
        }
        None
    }
}

fn boundary_at(chars: &[char], index: usize) -> bool {
    let before = if index == 0 {
        false
    } else {
        is_word_char(chars[index - 1])
    };
    let after = if index >= chars.len() {
        false
    } else {
        is_word_char(chars[index])
    };
    before != after
}

/// `output.split(/\r?\n/)`：按 `\n` 切，并吃掉紧挨着它的那一个 `\r`。
pub fn split_lines(value: &str) -> Vec<&str> {
    value
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .collect()
}
