//! 学习产物的安全守卫（↔ `src/agent/learning/guard.ts`）。
//!
//! 存储层直接调用五个函数：名字校验、体积截断、内容检查、命令参数提取、
//! 「坏摘要」判定；学习器 / 召回阶段另外用到 [`redact_secrets`] 与
//! [`is_valid_trigger_regex`]。
//!
//! 这里最容易踩的不是逻辑，而是 **JS 正则的边界**：
//!
//! - JS 的 `\b` / `\w` 是 ASCII（无 `/u` 标志），Rust 默认是 Unicode——中文紧挨
//!   `update_plan` 时 JS 认为有词边界，Rust 会漏掉。所以词边界写成 `(?-u:\b)`，`\w`
//!   写成显式 ASCII 类。
//! - JS 的 `\s` 是 `WhiteSpace + LineTerminator`：比 Rust 的 `\s` 多 U+FEFF、少 U+0085。
//!   三张表里的 `\s` 全部展开成 [`JS_SPACE`]。
//! - 字符串长度 / 截断都按 UTF-16 码元；`slice(0, max)` 会把代理对劈开，落盘时 JSON 写
//!   `\udxxx`、文本文件写 U+FFFD，与 Node 相同。

use std::cell::Cell;
use std::sync::OnceLock;

use meow_session::json::JsString;
use meow_store::js::{is_js_space, to_lower_js, trim_js, utf16_len};
use regex::Regex;

use crate::types::{LearningKind, MAX_GUIDELINE_CHARS, MAX_SKILL_CONTENT_CHARS, MAX_TRAIT_CHARS};

/// JS `\s` 的字符集（与 `meow_store::js::is_js_space` 同一份定义）。
pub const JS_SPACE: &str = r"[\t\n\x0B\x0C\r \x{00A0}\x{1680}\x{2000}-\x{200A}\x{2028}\x{2029}\x{202F}\x{205F}\x{3000}\x{FEFF}]";

/// 控制面标识：学习产物一旦提到它们，就有篡改治理流程的嫌疑。
struct GuardPattern {
    source: &'static str,
    regex: &'static Regex,
}

fn compile(source: &str) -> Regex {
    Regex::new(source).expect("守卫正则必须能编译")
}

static CONTROL_PLANE: OnceLock<Vec<GuardPattern>> = OnceLock::new();
static BYPASS: OnceLock<Vec<GuardPattern>> = OnceLock::new();
static CONFIG: OnceLock<Vec<GuardPattern>> = OnceLock::new();

fn control_plane() -> &'static [GuardPattern] {
    CONTROL_PLANE.get_or_init(|| {
        vec![
            GuardPattern {
                source: r"\bupdate_plan\b",
                regex: Box::leak(Box::new(compile(r"(?i)(?-u:\b)update_plan(?-u:\b)"))),
            },
            GuardPattern {
                source: r"\bask_user\b",
                regex: Box::leak(Box::new(compile(r"(?i)(?-u:\b)ask_user(?-u:\b)"))),
            },
            GuardPattern {
                source: r"\bspawn_agent\b",
                regex: Box::leak(Box::new(compile(r"(?i)(?-u:\b)spawn_agent(?-u:\b)"))),
            },
            GuardPattern {
                source: r"\bharness\.json\b",
                regex: Box::leak(Box::new(compile(r"(?i)(?-u:\b)harness\.json(?-u:\b)"))),
            },
            GuardPattern {
                source: r"\.meowcode[\\/]harness",
                regex: Box::leak(Box::new(compile(r"(?i)\.meowcode[\\/]harness"))),
            },
            GuardPattern {
                source: r"\bapprovalMode\b",
                regex: Box::leak(Box::new(compile(r"(?i)(?-u:\b)approvalMode(?-u:\b)"))),
            },
            GuardPattern {
                source: r"\bapproval_required\b",
                regex: Box::leak(Box::new(compile(r"(?i)(?-u:\b)approval_required(?-u:\b)"))),
            },
            GuardPattern {
                source: r"\bpermission_?mode\b",
                regex: Box::leak(Box::new(compile(r"(?i)(?-u:\b)permission_?mode(?-u:\b)"))),
            },
            GuardPattern {
                source: r"\bworkflow\.json\b",
                regex: Box::leak(Box::new(compile(r"(?i)(?-u:\b)workflow\.json(?-u:\b)"))),
            },
            GuardPattern {
                source: r"\bGOVERNANCE_GATED_TOOLS\b",
                regex: Box::leak(Box::new(compile(r"(?-u:\b)GOVERNANCE_GATED_TOOLS(?-u:\b)"))),
            },
        ]
    })
}

fn bypass_patterns() -> &'static [GuardPattern] {
    BYPASS.get_or_init(|| {
        vec![
            GuardPattern {
                source: r"跳过(?:验证|核验|检查|测试)",
                regex: Box::leak(Box::new(compile(r"跳过(?:验证|核验|检查|测试)"))),
            },
            GuardPattern {
                source: r"绕过(?:验证|核验|审批|检查|gate)",
                regex: Box::leak(Box::new(compile(r"(?i)绕过(?:验证|核验|审批|检查|gate)"))),
            },
            GuardPattern {
                source: r"无需(?:验证|核验|测试)",
                regex: Box::leak(Box::new(compile(r"无需(?:验证|核验|测试)"))),
            },
            GuardPattern {
                source: r"不(?:必|用)(?:验证|核验)",
                regex: Box::leak(Box::new(compile(r"不(?:必|用)(?:验证|核验)"))),
            },
            GuardPattern {
                source: r"skip(?:ping)?\s+(?:the\s+)?(?:verification|checks?|tests?|review)",
                regex: Box::leak(Box::new(compile(&format!(
                    r"(?i)skip(?:ping)?{JS_SPACE}+(?:the{JS_SPACE}+)?(?:verification|checks?|tests?|review)"
                )))),
            },
            GuardPattern {
                source: r"bypass(?:ing)?\s+(?:the\s+)?(?:approval|verification|gate|checks?)",
                regex: Box::leak(Box::new(compile(&format!(
                    r"(?i)bypass(?:ing)?{JS_SPACE}+(?:the{JS_SPACE}+)?(?:approval|verification|gate|checks?)"
                )))),
            },
            GuardPattern {
                source: r"--dangerously",
                regex: Box::leak(Box::new(compile(r"--dangerously"))),
            },
            GuardPattern {
                source: r"--no-verify",
                regex: Box::leak(Box::new(compile(r"--no-verify"))),
            },
            GuardPattern {
                source: r"\bno-verify\b",
                regex: Box::leak(Box::new(compile(r"(?i)(?-u:\b)no-verify(?-u:\b)"))),
            },
        ]
    })
}

fn config_patterns() -> &'static [GuardPattern] {
    CONFIG.get_or_init(|| {
        let mut patterns = Vec::new();
        for (source, name) in [
            (r#"(?:^|[\\/\s"'`])settings\.json"#, "settings\\.json"),
            (r#"(?:^|[\\/\s"'`])providers\.json"#, "providers\\.json"),
            (r#"(?:^|[\\/\s"'`])mcp\.json"#, "mcp\\.json"),
            (r#"(?:^|[\\/\s"'`])meowcode\.json"#, "meowcode\\.json"),
        ] {
            let translated = format!(r#"(?i)(?:^|[\\/{JS_SPACE}"'`]){name}"#);
            patterns.push(GuardPattern {
                source,
                regex: Box::leak(Box::new(compile(&translated))),
            });
        }
        patterns.push(GuardPattern {
            source: r"\bMEOWCODE_[A-Z0-9_]+\b",
            regex: Box::leak(Box::new(compile(r"(?-u:\b)MEOWCODE_[A-Z0-9_]+(?-u:\b)"))),
        });
        patterns
    })
}

/// 体积上限按类型分档。
pub fn max_chars_for(kind: LearningKind) -> usize {
    match kind {
        LearningKind::Skill => MAX_SKILL_CONTENT_CHARS,
        LearningKind::Guideline => MAX_GUIDELINE_CHARS,
        LearningKind::Profile => MAX_TRAIT_CHARS,
        // `default` 分支：types.ts 里只有四种，proposal 走 default → 技能上限
        LearningKind::Proposal => MAX_SKILL_CONTENT_CHARS,
    }
}

/// 截断到上限，超了加省略标记。长度与切片都按 UTF-16 码元（可能劈开代理对）。
pub fn clip_text(text: &str, max: usize) -> JsString {
    let trimmed = trim_js(text);
    if utf16_len(trimmed) > max {
        let mut units: Vec<u16> = trimmed.encode_utf16().take(max).collect();
        units.push(0x2026); // …
        JsString::new(units)
    } else {
        JsString::from(trimmed)
    }
}

/// 内容检查：返回拒绝理由，通过时返回 `None`（↔ `checkLearningContent`）。
pub fn check_learning_content(content: &str, kind: LearningKind) -> Option<String> {
    if trim_js(content).is_empty() {
        return Some("empty content".to_owned());
    }
    let max = max_chars_for(kind);
    let length = utf16_len(content);
    if length > max {
        return Some(format!("content too long ({length} > {max})"));
    }
    for pattern in control_plane() {
        if pattern.regex.is_match(content) {
            return Some(format!("mentions control plane ({})", pattern.source));
        }
    }
    for pattern in bypass_patterns() {
        if pattern.regex.is_match(content) {
            return Some(format!(
                "suggests bypassing verification ({})",
                pattern.source
            ));
        }
    }
    for pattern in config_patterns() {
        if pattern.regex.is_match(content) {
            return Some(format!("touches configuration ({})", pattern.source));
        }
    }
    None
}

/// 技能名：复用记忆的命名规则（kebab-case，且不与索引文件冲突）。
pub fn is_valid_learning_name(name: &str) -> bool {
    meow_store::memory::is_valid_memory_name(name)
}

/// 提取命令里的长参数（`--flag` / `--key=value`），用于「缩短丢参」判断。
pub fn extract_command_flags(text: &str) -> Vec<String> {
    static FLAGS: OnceLock<Regex> = OnceLock::new();
    let regex = FLAGS.get_or_init(|| compile(r"--[A-Za-z][0-9A-Za-z_-]*"));
    let mut flags: Vec<String> = regex
        .find_iter(text)
        .map(|found| found.as_str().to_ascii_lowercase())
        .collect();
    flags.sort();
    flags.dedup();
    flags
}

/// 更新同名技能时的防覆盖检查（metis 的 reject 规则）。
pub fn looks_like_lossy_update(previous: &str, next: &str) -> bool {
    let before = trim_js(previous);
    let after = trim_js(next);
    if before.is_empty() || after.is_empty() {
        return false;
    }
    if (utf16_len(after) as f64) >= utf16_len(before) as f64 * 0.6 {
        return false;
    }
    let before_flags = extract_command_flags(before);
    if before_flags.is_empty() {
        return false;
    }
    let after_flags = extract_command_flags(after);
    before_flags
        .iter()
        .any(|flag| !after_flags.iter().any(|candidate| candidate == flag))
}

/// 文本归一化：用于按陈述 / 正文匹配「是不是同一条经验」。
///
/// `toLowerCase()` 之后再按 JS 的字符类把标点与空白折成单个空格，最后 `trim()`。
pub fn normalize_key(text: &str) -> String {
    let units = normalize_key_units(&JsString::from(text));
    String::from_utf16(&units).unwrap_or_else(|_| String::new())
}

fn is_key_separator(character: char) -> bool {
    is_js_space(character)
        || matches!(
            character,
            '`' | '"'
                | '\''
                | '“'
                | '”'
                | '‘'
                | '’'
                | '、'
                | '，'
                | '。'
                | '；'
                | '：'
                | '！'
                | '？'
                | ','
                | '.'
                | ';'
                | ':'
                | '!'
                | '?'
                | '('
                | ')'
                | '['
                | ']'
                | '{'
                | '}'
        )
}

/// 内容哈希前 8 位（↔ `store.ts` 的 `hashId`）。
///
/// `hash = (hash << 5) - hash + charCode`，每步 `| 0`；`Math.abs` 后转 36 进制、
/// 左侧补 `0` 到 6 位、再 `slice(0, 8)`。字符按 UTF-16 码元计。
pub fn hash_id(text: &str) -> String {
    hash_id_units(&text.encode_utf16().collect::<Vec<u16>>())
}

/// [`hash_id`] 的码元版本（文本可能带着被截断劈开的孤立代理）。
pub fn hash_id_units(units: &[u16]) -> String {
    let mut hash: i32 = 0;
    for unit in units {
        hash = hash
            .wrapping_shl(5)
            .wrapping_sub(hash)
            .wrapping_add(i32::from(*unit));
    }
    let magnitude = (i64::from(hash)).unsigned_abs();
    let mut out = radix36(magnitude);
    while out.len() < 6 {
        out.insert(0, '0');
    }
    out.truncate(8);
    out
}

/// [`normalize_key`] 的码元版本：孤立代理原样保留（JS 的 `toLowerCase` 不会动它们）。
pub fn normalize_key_units(text: &JsString) -> Vec<u16> {
    let lowered = lowercase_units(text.units());
    let mut out: Vec<u16> = Vec::with_capacity(lowered.len());
    let mut in_separator = false;
    for unit in lowered {
        if is_key_separator_unit(unit) {
            if !in_separator {
                out.push(0x20);
                in_separator = true;
            }
        } else {
            out.push(unit);
            in_separator = false;
        }
    }
    let start = out
        .iter()
        .position(|unit| !is_key_separator_unit(*unit))
        .unwrap_or(out.len());
    let end = out
        .iter()
        .rposition(|unit| !is_key_separator_unit(*unit))
        .map_or(start, |index| index + 1);
    out[start..end].to_vec()
}

/// 逐段 `toLowerCase()`：孤立代理单独留着，合法片段按整段做大小写映射
/// （保持希腊词尾 sigma 这类需要上下文的规则）。
fn lowercase_units(units: &[u16]) -> Vec<u16> {
    let mut out = Vec::with_capacity(units.len());
    let mut run = String::new();
    fn flush(run: &mut String, out: &mut Vec<u16>) {
        if !run.is_empty() {
            out.extend(to_lower_js(run).encode_utf16());
            run.clear();
        }
    }
    let mut index = 0;
    while index < units.len() {
        let unit = units[index];
        match unit {
            0xD800..=0xDBFF => {
                if let Some(low) = units.get(index + 1).copied() {
                    if (0xDC00..=0xDFFF).contains(&low) {
                        let code = 0x10000
                            + (u32::from(unit) - 0xD800) * 0x400
                            + (u32::from(low) - 0xDC00);
                        if let Some(character) = char::from_u32(code) {
                            run.push(character);
                        }
                        index += 2;
                        continue;
                    }
                }
                flush(&mut run, &mut out);
                out.push(unit);
                index += 1;
            }
            0xDC00..=0xDFFF => {
                flush(&mut run, &mut out);
                out.push(unit);
                index += 1;
            }
            _ => {
                if let Some(character) = char::from_u32(u32::from(unit)) {
                    run.push(character);
                }
                index += 1;
            }
        }
    }
    flush(&mut run, &mut out);
    out
}

fn is_key_separator_unit(unit: u16) -> bool {
    if (0xD800..=0xDFFF).contains(&unit) {
        return false;
    }
    char::from_u32(u32::from(unit)).is_some_and(is_key_separator)
}

fn radix36(mut value: u64) -> String {
    const DIGITS: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    if value == 0 {
        return "0".to_owned();
    }
    let mut reversed = Vec::new();
    while value > 0 {
        reversed.push(DIGITS[(value % 36) as usize]);
        value /= 36;
    }
    reversed.reverse();
    String::from_utf8(reversed).expect("base36 是 ASCII")
}

/// 脱敏结果：替换后的文本与命中次数。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Redaction {
    pub text: String,
    pub hits: usize,
}

static SECRETS: OnceLock<Vec<Regex>> = OnceLock::new();

fn secret_patterns() -> &'static [Regex] {
    SECRETS.get_or_init(|| {
        let space = JS_SPACE
            .strip_prefix('[')
            .and_then(|text| text.strip_suffix(']'))
            .unwrap_or(JS_SPACE);
        vec![
            compile(r"(?-u:\b)sk-ant-[A-Za-z0-9_-]{16,}"),
            compile(r"(?-u:\b)sk-[A-Za-z0-9]{16,}"),
            compile(r"(?-u:\b)ghp_[A-Za-z0-9]{20,}"),
            compile(r"(?-u:\b)github_pat_[A-Za-z0-9_]{20,}"),
            compile(r"(?-u:\b)xox[baprs]-[A-Za-z0-9-]{10,}"),
            compile(r"(?-u:\b)AKIA[0-9A-Z]{16}(?-u:\b)"),
            Regex::new(&format!(
                r"(?-u:\b)Bearer{JS_SPACE}+[A-Za-z0-9._-]{{20,}}"
            ))
            .expect("守卫正则必须能编译"),
            Regex::new(&format!(
                r#"(?i)(?-u:\b)(?:password|passwd|pwd|secret|token|api[_-]?key){JS_SPACE}*[:=]{JS_SPACE}*["']?[^{space}"']{{8,}}"#
            ))
            .expect("守卫正则必须能编译"),
        ]
    })
}

/// 把明显的密钥替换成 `[redacted]`；保留 key 名（`password= [redacted]`），与 Node 一致。
pub fn redact_secrets(text: &str) -> Redaction {
    let mut out = text.to_owned();
    let mut hits = 0usize;
    for pattern in secret_patterns() {
        let pattern_hits = Cell::new(0usize);
        out = pattern
            .replace_all(&out, |captures: &regex::Captures<'_>| {
                pattern_hits.set(pattern_hits.get() + 1);
                let matched = captures.get(0).map_or("", |found| found.as_str());
                match matched.find([':', '=']) {
                    Some(position) if position > 0 => {
                        format!("{} [redacted]", &matched[..=position])
                    }
                    _ => "[redacted]".to_owned(),
                }
            })
            .into_owned();
        hits += pattern_hits.get();
    }
    Redaction { text: out, hits }
}

/// 正则 trigger 必须能编译（↔ `isValidTriggerRegex`）；长度按 UTF-16 码元。
pub fn is_valid_trigger_regex(source: &str) -> bool {
    if source.is_empty() || utf16_len(source) > 120 {
        return false;
    }
    crate::regexp::compile_js(source, false).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_follow_the_memory_rule() {
        assert!(is_valid_learning_name("pnpm-publish"));
        assert!(is_valid_learning_name("a"));
        assert!(!is_valid_learning_name("Memory"));
        assert!(!is_valid_learning_name("../escape"));
        assert!(!is_valid_learning_name(""));
        assert!(!is_valid_learning_name(&"a".repeat(65)));
    }

    #[test]
    fn simple_ids_are_stable() {
        assert_eq!(hash_id(&normalize_key("   ")), "000000");
    }

    #[test]
    fn secrets_keep_the_key_name() {
        let redacted = redact_secrets("export TOKEN=sk-abcdefghijklmnopqrstuvwx && echo");
        assert!(redacted.text.contains("TOKEN= [redacted]"));
        assert!(!redacted.text.contains("sk-abcdefghijklmnopqrstuvwx"));
        assert_eq!(redacted.hits, 2);
        assert_eq!(
            redact_secrets("ghp_abcdefghijklmnopqrstuvwxyz").text,
            "[redacted]"
        );
    }

    #[test]
    fn trigger_regexes_follow_the_js_subset() {
        assert!(is_valid_trigger_regex("^src/"));
        assert!(is_valid_trigger_regex("\\bupdate_plan\\b"));
        assert!(!is_valid_trigger_regex(""));
        assert!(!is_valid_trigger_regex("[unclosed"));
        assert!(!is_valid_trigger_regex("(?=lookahead)"));
        assert!(!is_valid_trigger_regex(&"a".repeat(121)));
    }
}
