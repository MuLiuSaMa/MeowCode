//! JS 正则 → Rust 正则的机械翻译。
//!
//! 三个源模块里的正则全部是「纯判定」：要么 `test()`（存在性），要么 `replace()` / `split()`。
//! 直接把它们喂给 `regex` crate 会在四个地方偏离 Node：
//!
//! 1. **`\s` 字符集不同**。JS 的 `\s` 含 U+FEFF、不含 U+0085；Rust 的 Unicode `\s`（White_Space）
//!    正好相反。命令里出现零宽不换行空格 / NEL 时，归一化与分段结果会差一截。
//! 2. **`\b` 语义不同**。JS（非 `u` 模式）的 `\b` 只认 ASCII 词字符 `[A-Za-z0-9_]`；Rust 默认按
//!    Unicode 词字符算，`中diskpart文` 这种 CJK 夹心的命令会从「命中」变成「不命中」。翻译成
//!    `(?-u:\b)`（ASCII 词边界）即可逐字对齐。
//! 3. **大小写不敏感不同**。JS 的 `/i` 对 ASCII 字母是「非 ASCII 字符绝不与 ASCII 字母互相折叠」
//!    （`ſ` 不匹配 `s`、U+212A 不匹配 `k`），而 Rust 的 `(?i)` 用 Unicode 简单折叠会放行它们。
//!    翻译器把 ASCII 字母展开成 `[aA]`，等价于 JS 在「模式全是 ASCII 字母」时的行为。
//! 4. **前瞻不支持**。`regex` crate 没有 lookaround，而 `test()` 只关心「有没有匹配」，
//!    把 `(?=X)` 换成 `(?:X)` 消费掉一个字符不改变存在性。`replace` / `split` 用的模式里
//!    没有前瞻，翻译器对它们直接拒绝（`allow_lookahead = false`），防止悄悄改语义。
//!
//! 另外 `-u` 模式（`(?i-u:…)`）里不允许非 ASCII 字面量与取反字符类（"pattern can match invalid
//! UTF-8"），所以不用「整段包一层 `-u`」的写法，而是逐字符改写——这也让翻译结果能直接读。

use regex::Regex;

/// JS `\s` 的字符集（不含方括号，可直接嵌进别的字符类）。
///
/// 比 Rust 的 Unicode `\s` 多 U+FEFF、少 U+0085；与 `meow_store::js::is_js_space` 同源。
pub const JS_SPACE_BODY: &str = "\t\n\u{0B}\u{0C}\r \u{00A0}\u{1680}\u{2000}-\u{200A}\u{2028}\u{2029}\u{202F}\u{205F}\u{3000}\u{FEFF}";

/// 把 JS 正则源码翻译成 `regex` crate 能编译的源码。
///
/// `allow_lookahead` 只对 `test()` 用的模式为真——`replace` / `split` 依赖匹配位置，不能吞字符。
pub fn translate(pattern: &str, case_insensitive: bool, allow_lookahead: bool) -> String {
    let chars: Vec<char> = pattern.chars().collect();
    let mut out = String::with_capacity(pattern.len() * 3);
    let mut index = 0;
    let mut in_class = false;

    while index < chars.len() {
        let c = chars[index];
        if in_class {
            match c {
                // 类内的 `[` 在 JS 里是字面量；Rust 支持嵌套字符类，必须转义。
                '[' => {
                    out.push_str("\\[");
                    index += 1;
                }
                ']' => {
                    out.push(']');
                    in_class = false;
                    index += 1;
                }
                '\\' => {
                    let next = chars
                        .get(index + 1)
                        .copied()
                        .unwrap_or_else(|| panic!("正则 {pattern:?} 以孤立的反斜杠结尾"));
                    match next {
                        's' => out.push_str(JS_SPACE_BODY),
                        // JS 的 `\/` 只是转义斜杠，Rust 不认这个转义序列。
                        '/' => out.push('/'),
                        _ => {
                            out.push('\\');
                            out.push(next);
                        }
                    }
                    index += 2;
                }
                _ => {
                    if case_insensitive && c.is_ascii_alphabetic() {
                        // `a-z` 这类区间补上另一种大小写；单个字母补成 `xX`。
                        let range_high = chars.get(index + 2).copied().filter(|high| {
                            chars.get(index + 1) == Some(&'-')
                                && high.is_ascii_alphabetic()
                                && *high > c
                        });
                        if let Some(high) = range_high {
                            out.push(c.to_ascii_lowercase());
                            out.push('-');
                            out.push(high.to_ascii_lowercase());
                            out.push(c.to_ascii_uppercase());
                            out.push('-');
                            out.push(high.to_ascii_uppercase());
                            index += 3;
                        } else {
                            out.push(c.to_ascii_lowercase());
                            out.push(c.to_ascii_uppercase());
                            index += 1;
                        }
                    } else {
                        out.push(c);
                        index += 1;
                    }
                }
            }
            continue;
        }

        match c {
            '\\' => {
                let next = chars
                    .get(index + 1)
                    .copied()
                    .unwrap_or_else(|| panic!("正则 {pattern:?} 以孤立的反斜杠结尾"));
                match next {
                    's' => {
                        out.push('[');
                        out.push_str(JS_SPACE_BODY);
                        out.push(']');
                    }
                    'b' => out.push_str("(?-u:\\b)"),
                    'B' => out.push_str("(?-u:\\B)"),
                    '/' => out.push('/'),
                    _ => {
                        out.push('\\');
                        out.push(next);
                    }
                }
                index += 2;
            }
            '[' => {
                out.push('[');
                in_class = true;
                index += 1;
            }
            '(' if chars.get(index + 1) == Some(&'?') => match chars.get(index + 2) {
                Some(':') => {
                    out.push_str("(?:");
                    index += 3;
                }
                Some('=') => {
                    assert!(
                        allow_lookahead,
                        "正则 {pattern:?} 含前瞻，但它是给 replace/split 用的——吞掉字符会改语义"
                    );
                    out.push_str("(?:");
                    index += 3;
                }
                other => panic!("正则 {pattern:?} 用了不支持的分组语法 (?{other:?}"),
            },
            _ if case_insensitive && c.is_ascii_alphabetic() => {
                out.push('[');
                out.push(c.to_ascii_lowercase());
                out.push(c.to_ascii_uppercase());
                out.push(']');
                index += 1;
            }
            _ => {
                out.push(c);
                index += 1;
            }
        }
    }

    assert!(!in_class, "正则 {pattern:?} 的字符类没有闭合");
    out
}

/// `RegExp.prototype.test` 用的模式。
pub fn js_test(pattern: &str, case_insensitive: bool) -> Regex {
    Regex::new(&translate(pattern, case_insensitive, true))
        .unwrap_or_else(|error| panic!("正则 {pattern:?} 翻译后无法编译：{error}"))
}

/// `String.prototype.replace` / `split` 用的模式（禁止前瞻）。
pub fn js_transform(pattern: &str, case_insensitive: bool) -> Regex {
    Regex::new(&translate(pattern, case_insensitive, false))
        .unwrap_or_else(|error| panic!("正则 {pattern:?} 翻译后无法编译：{error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn js_whitespace_class_is_not_rust_whitespace() {
        let re = js_test(r"\s", false);
        assert!(re.is_match("\u{FEFF}"), "JS 的 \\s 含 U+FEFF");
        assert!(!re.is_match("\u{85}"), "JS 的 \\s 不含 U+0085");
        assert!(re.is_match("\u{3000}"));
    }

    #[test]
    fn word_boundaries_stay_ascii() {
        let re = js_test(r"\bdiskpart\b", true);
        assert!(re.is_match("中diskpart文"), "CJK 不是 JS 的词字符");
        assert!(
            re.is_match("\u{1F600}diskpart\u{1F600}"),
            "emoji 不是 JS 的词字符"
        );
        assert!(!re.is_match("xdiskpartx"));
    }

    #[test]
    fn case_folding_never_crosses_ascii_and_non_ascii() {
        let re = js_test(r"diskpart", true);
        assert!(re.is_match("DISKPART"));
        assert!(!re.is_match("di\u{17F}kpart"), "ſ 不该折叠成 s");
        assert!(!re.is_match("dis\u{212A}part"), "U+212A 不该折叠成 k");
    }

    #[test]
    fn lookahead_becomes_consuming_for_test_patterns() {
        let re = js_test(r"~(?=\s|$)", false);
        assert!(re.is_match("cd ~"));
        assert!(re.is_match("cd ~ && ls"));
        assert!(!re.is_match("cd ~x"));
        // replace/split 用的模式遇到前瞻必须直接拒绝
        assert!(std::panic::catch_unwind(|| js_transform(r"(?=x)", false)).is_err());
    }

    #[test]
    fn ranges_inside_classes_gain_both_cases() {
        let re = js_test(r"-[a-z]*r[a-z]*$", true);
        assert!(re.is_match("-Recurse"));
        assert!(re.is_match("-RECURSE"));
        assert!(re.is_match("-r"));
    }
}
