//! JS `RegExp` 常用语法到 `regex` crate 的翻译。
//!
//! 学习层有三处要跑「用户/模型写出来的」正则：召回 trigger、控制面守卫（已在
//! [`crate::guard`] 里逐条钉死）、以及 `isValidTriggerRegex`。Node 的 `RegExp`
//! 与 Rust 的 `regex` 不是同一套语法，这里只做**能翻译的部分**：
//!
//! - `\b` / `\B`：JS 无 `u` 标志时按 ASCII 词字符判定，翻译成 `(?-u:\b)`；
//! - `\d` / `\w` / `\s`：JS 都是 ASCII（`\s` 是 `WhiteSpace + LineTerminator`），
//!   逐项展开；`\s` 复用 [`crate::guard::JS_SPACE`]；
//! - `.`：JS 不匹配 `\n` / `\r` / U+2028 / U+2029，翻译成显式字符类；
//! - `[]` / `[^]`：JS 的「永不匹配 / 匹配任意字符」；
//! - `\uXXXX`：Rust 写成 `\x{XXXX}`；`\xNN` 两边同形；
//! - 非 `u` 模式下的 identity escape（`\p`、`\!` 之类）；
//! - 命名组 `(?<name>…)` → `(?P<name>…)`。
//!
//! 明确翻不了、直接当「不匹配」的：环视（`(?=` / `(?!` / `(?<=` / `(?<!`）、
//! 反向引用（`\1`）、含孤立代理的转义。Node 能编译而这里拒绝时，`normalizeTrigger`
//! 会少保留一条 trigger —— 契约用例避开了这些形状，偏差写进 README。

use regex::{Regex, RegexBuilder};

use crate::guard::JS_SPACE;

/// 按 JS 语义编译：默认无 `u` 标志，`case_insensitive` 对应 `i` 标志。
pub(crate) fn compile_js(source: &str, case_insensitive: bool) -> Option<Regex> {
    let translated = translate(source)?;
    RegexBuilder::new(&translated)
        .case_insensitive(case_insensitive)
        .build()
        .ok()
}

fn translate(source: &str) -> Option<String> {
    let characters: Vec<char> = source.chars().collect();
    let mut out = String::with_capacity(source.len());
    let mut index = 0;
    let mut in_class = false;

    while index < characters.len() {
        let character = characters[index];

        if character == '\\' {
            let next = *characters.get(index + 1)?;
            index += 2;
            translate_escape(next, &characters, &mut index, in_class, &mut out)?;
            continue;
        }

        if in_class {
            if character == ']' {
                out.push(']');
                in_class = false;
            } else {
                out.push(character);
            }
            index += 1;
            continue;
        }

        match character {
            '[' => {
                if characters.get(index + 1) == Some(&']') {
                    // JS `[]` 永不匹配。
                    out.push_str("(?!)");
                    index += 2;
                    continue;
                }
                if characters.get(index + 1) == Some(&'^')
                    && characters.get(index + 2) == Some(&']')
                {
                    // JS `[^]` 匹配任意字符（含换行）。
                    out.push_str("(?s:.)");
                    index += 3;
                    continue;
                }
                out.push('[');
                in_class = true;
            }
            '.' => out.push_str("[^\\n\\r\\x{2028}\\x{2029}]"),
            ']' => out.push_str("\\]"),
            '}' => out.push_str("\\}"),
            '(' => {
                if characters.get(index + 1) == Some(&'?') {
                    let after = characters.get(index + 2).copied();
                    match after {
                        Some(':') => {
                            out.push_str("(?:");
                            index += 3;
                            continue;
                        }
                        Some('=') | Some('!') => return None,
                        Some('<') => {
                            match characters.get(index + 3).copied() {
                                Some('=') | Some('!') => return None,
                                Some('P') => return None,
                                _ => {}
                            }
                            // `(?<name>` → `(?P<name>`；名字只允许 JS 的标识符字符。
                            let mut cursor = index + 3;
                            while cursor < characters.len() && characters[cursor] != '>' {
                                let name = characters[cursor];
                                if !(name.is_ascii_alphanumeric()
                                    || name == '_'
                                    || name == '$'
                                    || !name.is_ascii())
                                {
                                    return None;
                                }
                                cursor += 1;
                            }
                            if cursor == characters.len() || cursor == index + 3 {
                                return None;
                            }
                            out.push_str("(?P<");
                            out.extend(characters[index + 3..cursor].iter());
                            out.push('>');
                            index = cursor + 1;
                            continue;
                        }
                        _ => return None,
                    }
                }
                out.push('(');
            }
            '{' => {
                if let Some(close) = quantifier_end(&characters, index) {
                    out.extend(characters[index..=close].iter());
                    index = close + 1;
                    continue;
                }
                out.push_str("\\{");
            }
            _ => out.push(character),
        }
        index += 1;
    }

    if in_class {
        return None;
    }
    Some(out)
}

fn translate_escape(
    next: char,
    characters: &[char],
    index: &mut usize,
    in_class: bool,
    out: &mut String,
) -> Option<()> {
    match next {
        'b' => {
            if in_class {
                out.push_str("\\x08");
            } else {
                out.push_str("(?-u:\\b)");
            }
        }
        'B' => {
            if in_class {
                return None;
            }
            out.push_str("(?-u:\\B)");
        }
        'd' => {
            if in_class {
                out.push_str("0-9");
            } else {
                out.push_str("[0-9]");
            }
        }
        'D' => {
            if in_class {
                out.push_str("\\D");
            } else {
                out.push_str("[^0-9]");
            }
        }
        'w' => {
            if in_class {
                out.push_str("0-9A-Za-z_");
            } else {
                out.push_str("[0-9A-Za-z_]");
            }
        }
        'W' => {
            if in_class {
                out.push_str("\\W");
            } else {
                out.push_str("[^0-9A-Za-z_]");
            }
        }
        's' => {
            let inner = JS_SPACE
                .strip_prefix('[')
                .and_then(|text| text.strip_suffix(']'))
                .unwrap_or(JS_SPACE);
            if in_class {
                out.push_str(inner);
            } else {
                out.push_str(JS_SPACE);
            }
        }
        'S' => {
            if in_class {
                out.push_str("\\S");
            } else {
                let inner = JS_SPACE
                    .strip_prefix('[')
                    .and_then(|text| text.strip_suffix(']'))
                    .unwrap_or(JS_SPACE);
                out.push_str("[^");
                out.push_str(inner);
                out.push(']');
            }
        }
        'u' => {
            if characters.get(*index) == Some(&'{') {
                // 这是 `u` 标志下的语法，JS 无标志时会当字面量；直接拒绝更安全。
                return None;
            }
            let code = take_hex(characters, index, 4)?;
            char::from_u32(code)?;
            out.push_str("\\x{");
            out.push_str(&format!("{code:X}"));
            out.push('}');
        }
        'x' => {
            let code = take_hex(characters, index, 2)?;
            out.push_str("\\x");
            out.push_str(&format!("{code:02X}"));
        }
        '0' => {
            if characters.get(*index).is_some_and(char::is_ascii_digit) {
                return None;
            }
            out.push_str("\\x00");
        }
        '1'..='9' => return None,
        'c' => {
            let letter = *characters.get(*index)?;
            if !letter.is_ascii_alphabetic() {
                return None;
            }
            *index += 1;
            let code = (letter.to_ascii_uppercase() as u32) % 32;
            out.push_str(&format!("\\x{code:02X}"));
        }
        'f' => out.push_str("\\x0C"),
        'n' => out.push_str("\\x0A"),
        'r' => out.push_str("\\x0D"),
        't' => out.push_str("\\x09"),
        'v' => out.push_str("\\x0B"),
        'k' => {
            if characters.get(*index) == Some(&'<') {
                return None;
            }
            out.push('k');
        }
        'p' | 'P' => out.push(next),
        _ => {
            if is_regex_meta(next) {
                out.push('\\');
                out.push(next);
            } else {
                out.push(next);
            }
        }
    }
    Some(())
}

fn is_regex_meta(character: char) -> bool {
    matches!(
        character,
        '.' | '*' | '+' | '?' | '(' | ')' | '[' | ']' | '{' | '}' | '|' | '^' | '$' | '\\'
    )
}

fn take_hex(characters: &[char], index: &mut usize, count: usize) -> Option<u32> {
    let mut value = 0u32;
    for _ in 0..count {
        let digit = characters.get(*index)?.to_digit(16)?;
        value = value * 16 + digit;
        *index += 1;
    }
    Some(value)
}

/// `{n}` / `{n,}` / `{n,m}` 的结束下标；不是量词时返回 `None`（JS 会当字面量）。
fn quantifier_end(characters: &[char], start: usize) -> Option<usize> {
    let mut index = start + 1;
    let digits_start = index;
    while characters.get(index).is_some_and(char::is_ascii_digit) {
        index += 1;
    }
    if index == digits_start {
        return None;
    }
    if characters.get(index) == Some(&',') {
        index += 1;
        while characters.get(index).is_some_and(char::is_ascii_digit) {
            index += 1;
        }
    }
    if characters.get(index) == Some(&'}') {
        Some(index)
    } else {
        None
    }
}
