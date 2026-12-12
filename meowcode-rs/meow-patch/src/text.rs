//! 文本文件的编码与行尾边界（对齐 `src/agent/edit-content.ts`）。
//!
//! 关键约束：`read_file` 按行切分后用 `\n` 拼回，模型看到的永远是 LF 文本；而 Windows 上的
//! 源文件常是 CRLF。若按原文精确匹配 oldString，任何跨行编辑都会失败——所以匹配必须逐级放宽。
//!
//! 匹配策略（从严格到宽松，命中即停）：exact → line-ending → line-number-prefix →
//! rstrip → trim → unicode。无论命中哪一级，**替换始终落在原文的真实偏移上**：
//! 绝不把归一化后的文本写回，否则会把弯引号"修正"成直引号，制造出用户没要求的 diff。
//!
//! 所有对外的偏移（`LocatedText.start` / `end`、`applyTextEdit` 的 `positions`）都是
//! **UTF-16 码元**，与 Node 的 `String.prototype.length` 同一口径。

use std::borrow::Cow;

use meow_store::js::{is_js_space, trim_js, utf16_len};
use serde::{Deserialize, Serialize};

use crate::utf16;

/// 单个文本文件的处理上限；读工具只取头部，写与编辑超过即拒绝整文件改写。
pub const MAX_TEXT_BYTES: u64 = 4 * 1024 * 1024;

/// `looksBinary` 的 NUL 嗅探窗口。
const BINARY_SNIFF_BYTES: usize = 4096;

/// BOM 字符。`readTextFile` 保留它，交给调用方在写回时还原。
const BOM: char = '\u{FEFF}';

// ---------------------------------------------------------------------------
// 行尾
// ---------------------------------------------------------------------------

/// `LineEnding`：`"\r\n"` / `"\n"`。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LineEnding {
    Crlf,
    Lf,
}

impl LineEnding {
    pub const fn as_str(self) -> &'static str {
        match self {
            LineEnding::Crlf => "\r\n",
            LineEnding::Lf => "\n",
        }
    }
}

impl Serialize for LineEnding {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for LineEnding {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        match text.as_str() {
            "\r\n" => Ok(LineEnding::Crlf),
            "\n" => Ok(LineEnding::Lf),
            other => Err(serde::de::Error::custom(format!(
                "unknown line ending: {other:?}"
            ))),
        }
    }
}

/// `detectLineEnding`：只要出现过一次 `\r\n` 就算 CRLF 文件。
pub fn detect_line_ending(content: &str) -> LineEnding {
    if content.contains("\r\n") {
        LineEnding::Crlf
    } else {
        LineEnding::Lf
    }
}

/// `forceLineEnding`：先把所有换行归一成 LF（`\r\n` 与落单的 `\r` 都算换行），再统一成目标行尾。
pub fn force_line_ending(content: &str, ending: LineEnding) -> String {
    let lf = content.replace("\r\n", "\n").replace('\r', "\n");
    match ending {
        LineEnding::Crlf => lf.replace('\n', "\r\n"),
        LineEnding::Lf => lf,
    }
}

/// `withBom`：只在需要时前置 BOM，内容本身不动。
pub fn with_bom(content: &str, bom: bool) -> String {
    if bom {
        let mut out = String::with_capacity(content.len() + 3);
        out.push(BOM);
        out.push_str(content);
        out
    } else {
        content.to_owned()
    }
}

// ---------------------------------------------------------------------------
// 匹配层级
// ---------------------------------------------------------------------------

/// `EditLevel`：逐级放宽的匹配层级。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EditLevel {
    Exact,
    LineEnding,
    LineNumberPrefix,
    Rstrip,
    Trim,
    Unicode,
}

/// `LEVEL_ORDER`：`locateAll` 的默认层级顺序（严格优先，保证"能精确匹配就绝不模糊匹配"）。
pub const LEVEL_ORDER: [EditLevel; 6] = [
    EditLevel::Exact,
    EditLevel::LineEnding,
    EditLevel::LineNumberPrefix,
    EditLevel::Rstrip,
    EditLevel::Trim,
    EditLevel::Unicode,
];

/// `LEVEL_LABEL`：回执里告诉模型"这次是靠容错匹配上的"，便于它下次写得更准。
pub const LEVEL_LABEL: [(EditLevel, &str); 6] = [
    (EditLevel::Exact, "exact match"),
    (EditLevel::LineEnding, "line endings normalized"),
    (EditLevel::LineNumberPrefix, "line-number prefix stripped"),
    (EditLevel::Rstrip, "trailing whitespace ignored"),
    (EditLevel::Trim, "indentation ignored"),
    (EditLevel::Unicode, "quotes/dashes normalized"),
];

/// `LEVEL_LABEL[level]`。
pub fn level_label(level: EditLevel) -> &'static str {
    LEVEL_LABEL
        .iter()
        .find(|(key, _)| *key == level)
        .map_or("", |(_, label)| label)
}

/// `LocatedText`：一次命中，`start` / `end` 是 UTF-16 码元偏移。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct LocatedText {
    pub start: usize,
    pub end: usize,
    pub ending: LineEnding,
    pub level: EditLevel,
}

/// 命中处的行尾：取该行真实的 `\n` 前一个字符，避免整文件行尾不一致时误判。
/// Node 的入参是码元偏移；这里收字节偏移——`\n` 自身是单码元，两种口径的"前一个字符"
/// 判断结果一致，而省掉一次 O(n) 的换算。
fn ending_at_byte(content: &str, byte: usize) -> LineEnding {
    let from = byte.min(content.len());
    match content[from..].find('\n') {
        None => detect_line_ending(content),
        Some(relative) => {
            let newline = from + relative;
            if newline > 0 && content.as_bytes()[newline - 1] == b'\r' {
                LineEnding::Crlf
            } else {
                LineEnding::Lf
            }
        }
    }
}

/// `normalizeUnicode`：弯引号 / 长破折号 / NBSP / 省略号归一。
fn normalize_unicode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}' | '\u{2032}' => out.push('\''),
            '\u{201C}' | '\u{201D}' | '\u{201E}' | '\u{201F}' | '\u{2033}' => out.push('"'),
            '\u{2013}' | '\u{2014}' | '\u{2015}' => out.push('-'),
            '\u{00A0}' => out.push(' '),
            '\u{2026}' => out.push_str("..."),
            other => out.push(other),
        }
    }
    out
}

/// `line.replace(/[ \t]+$/, "")`：只剥行尾的空格与制表符。
fn strip_trailing_spaces_tabs(line: &str) -> &str {
    line.trim_end_matches([' ', '\t'])
}

/// `line.replace(/^\s*\d+:\s?/, "")`：剥掉 read_file 的显示行号前缀。
/// `\s` 与 `\d` 的字符集不相交，所以不存在回溯歧义：前导空白跑完之后必须是数字、数字后面必须是冒号。
fn strip_line_number_prefix(line: &str) -> Cow<'_, str> {
    let rest = line.trim_start_matches(is_js_space);
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 {
        return Cow::Borrowed(line);
    }
    let Some(after_colon) = rest[digits..].strip_prefix(':') else {
        return Cow::Borrowed(line);
    };
    let mut out = after_colon;
    if let Some(ch) = out.chars().next() {
        if is_js_space(ch) {
            out = &out[ch.len_utf8()..];
        }
    }
    Cow::Owned(out.to_owned())
}

/// `lineKey`：整行比较时用的键。
fn line_key(level: EditLevel, line: &str) -> Cow<'_, str> {
    match level {
        EditLevel::LineNumberPrefix => {
            Cow::Owned(strip_trailing_spaces_tabs(&strip_line_number_prefix(line)).to_owned())
        }
        EditLevel::Rstrip => Cow::Borrowed(strip_trailing_spaces_tabs(line)),
        EditLevel::Trim => Cow::Borrowed(trim_js(line)),
        EditLevel::Unicode => Cow::Owned(trim_js(&normalize_unicode(line)).to_owned()),
        EditLevel::Exact | EditLevel::LineEnding => Cow::Borrowed(line),
    }
}

/// `singleLineCandidates`：单行 oldString 只做"针"的变换再精确搜索——偏移天然可靠，
/// 也不会把半行片段误判成整行。
fn single_line_candidates(needle: &str, level: EditLevel) -> Vec<String> {
    match level {
        EditLevel::Rstrip => vec![strip_trailing_spaces_tabs(needle).to_owned()],
        EditLevel::LineNumberPrefix => {
            vec![strip_line_number_prefix(needle).into_owned()]
        }
        EditLevel::Trim => vec![trim_js(needle).to_owned()],
        EditLevel::Unicode => vec![normalize_unicode(needle)],
        EditLevel::Exact | EditLevel::LineEnding => vec![needle.to_owned()],
    }
}

// ---------------------------------------------------------------------------
// 搜索原语：把"正则"拆成原子序列逐位匹配
// ---------------------------------------------------------------------------

/// 一个匹配原子。`searchFlexibleEol` 与 `searchUnicodeFlexible` 生成的模式都是
/// 「原子序列」——没有分支、没有量词，所以逐位匹配的结果与 JS 正则引擎一致
/// （`\r?\n` 的贪婪与回溯在同一个位置上是互斥的，不存在需要回溯的歧义）。
#[derive(Debug, Clone, Copy)]
enum Atom<'a> {
    /// 转义后的字面量（`escapeRegExp` 之后就是纯字面量）。
    Lit(&'a str),
    /// `['\u2018\u2019\u201A\u201B\u2032]`
    Quote,
    /// `["\u201C\u201D\u201E\u201F\u2033]`
    DoubleQuote,
    /// `[-\u2013\u2014\u2015]`
    Dash,
    /// `[ \u00A0]`
    Space,
    /// `\r?\n`
    FlexNewline,
}

impl Atom<'_> {
    /// 在 `rest` 开头匹配一个原子，返回消耗的字节数。
    fn consume(self, rest: &str) -> Option<usize> {
        match self {
            Atom::Lit(text) => rest.starts_with(text).then_some(text.len()),
            Atom::Quote => match_class(
                rest,
                &[
                    '\'', '\u{2018}', '\u{2019}', '\u{201A}', '\u{201B}', '\u{2032}',
                ],
            ),
            Atom::DoubleQuote => match_class(
                rest,
                &[
                    '"', '\u{201C}', '\u{201D}', '\u{201E}', '\u{201F}', '\u{2033}',
                ],
            ),
            Atom::Dash => match_class(rest, &['-', '\u{2013}', '\u{2014}', '\u{2015}']),
            Atom::Space => match_class(rest, &[' ', '\u{00A0}']),
            Atom::FlexNewline => {
                if rest.starts_with("\r\n") {
                    Some(2)
                } else if rest.starts_with('\n') {
                    Some(1)
                } else {
                    None
                }
            }
        }
    }
}

/// 字符类匹配单个码元（JS 无 `u` 标志的正则里，字符类只吃一个码元）。
fn match_class(rest: &str, set: &[char]) -> Option<usize> {
    let ch = rest.chars().next()?;
    set.contains(&ch).then_some(ch.len_utf8())
}

fn match_atoms_at(content: &str, atoms: &[Atom<'_>], start: usize) -> Option<usize> {
    let mut pos = start;
    for atom in atoms {
        pos += atom.consume(&content[pos..])?;
    }
    Some(pos)
}

/// 从 `from` 起找最靠左的命中，返回 `(起始字节, 结束字节)`。
fn find_atoms_from(content: &str, atoms: &[Atom<'_>], from: usize) -> Option<(usize, usize)> {
    let mut probe = from;
    loop {
        let start = match atoms[0] {
            // 首原子是字面量时直接跳到下一个候选位置，避免逐字节试探
            Atom::Lit(text) => content[probe..].find(text).map(|rel| probe + rel)?,
            _ => probe,
        };
        if let Some(end) = match_atoms_at(content, atoms, start) {
            return Some((start, end));
        }
        if start >= content.len() {
            return None;
        }
        probe = utf16::next_boundary(content, start + 1);
    }
}

/// 命中列表的公共部分：字节区间 → `LocatedText`。
fn located(content: &str, start: usize, end: usize, level: EditLevel) -> LocatedText {
    LocatedText {
        start: utf16::units_at(content, start),
        end: utf16::units_at(content, end),
        ending: ending_at_byte(content, start),
        level,
    }
}

/// 上一处命中结束之后从哪里继续扫描：JS 正则对零长匹配是 `lastIndex += 1`。
fn advance(content: &str, start: usize, end: usize) -> usize {
    if end > start {
        end
    } else {
        utf16::next_boundary(content, start + 1)
    }
}

/// `searchLiteral`：不重叠的字面子串搜索。
fn search_literal(content: &str, needle: &str, level: EditLevel, limit: usize) -> Vec<LocatedText> {
    let mut hits = Vec::new();
    if needle.is_empty() {
        return hits;
    }
    let mut at = 0usize;
    while let Some(relative) = content[at..].find(needle) {
        let start = at + relative;
        let end = start + needle.len();
        hits.push(located(content, start, end, level));
        if hits.len() >= limit {
            break;
        }
        at = end;
    }
    hits
}

/// `searchFlexibleEol`：只放宽换行处的 `\r`。
fn search_flexible_eol(content: &str, needle: &str, limit: usize) -> Vec<LocatedText> {
    let lf = needle.replace("\r\n", "\n").replace('\r', "\n");
    let segments: Vec<&str> = lf.split('\n').collect();
    let mut atoms: Vec<Atom<'_>> = Vec::with_capacity(segments.len() * 2);
    for (index, segment) in segments.iter().enumerate() {
        if index > 0 {
            atoms.push(Atom::FlexNewline);
        }
        atoms.push(Atom::Lit(segment));
    }

    let mut hits = Vec::new();
    let mut at = 0usize;
    while let Some((start, end)) = find_atoms_from(content, &atoms, at) {
        hits.push(located(content, start, end, EditLevel::LineEnding));
        if hits.len() >= limit {
            break;
        }
        at = advance(content, start, end);
        if at > content.len() {
            break;
        }
    }
    hits
}

/// `searchUnicodeFlexible`：把 ASCII 引号 / 破折号 / 空格扩成字符类，
/// 这样"文件里是弯引号、模型写直引号"也能命中，且命中位置仍是原文偏移。
fn search_unicode_flexible(content: &str, needle: &str, limit: usize) -> Vec<LocatedText> {
    let mut atoms: Vec<Atom<'_>> = Vec::new();
    for (byte, ch) in needle.char_indices() {
        atoms.push(match ch {
            '\'' => Atom::Quote,
            '"' => Atom::DoubleQuote,
            '-' => Atom::Dash,
            ' ' => Atom::Space,
            other => Atom::Lit(&needle[byte..byte + other.len_utf8()]),
        });
    }

    let mut hits = Vec::new();
    let mut at = 0usize;
    while let Some((start, end)) = find_atoms_from(content, &atoms, at) {
        hits.push(located(content, start, end, EditLevel::Unicode));
        if hits.len() >= limit {
            break;
        }
        at = advance(content, start, end);
        if at > content.len() {
            break;
        }
    }
    hits
}

/// 按行切分并保留每行在原文中的偏移；行尾 `\r` 不计入 `text`。
struct SourceLine<'a> {
    text: &'a str,
    /// 行首的 UTF-16 码元偏移。
    start: usize,
    /// 行尾（不含 `\r` / `\n`）的 UTF-16 码元偏移。
    text_end: usize,
    /// 下一行行首的 UTF-16 码元偏移。
    line_end: usize,
    /// 行首的字节偏移（只用来判命中处的行尾，省一次换算）。
    start_byte: usize,
}

fn split_lines_with_offsets(content: &str) -> Vec<SourceLine<'_>> {
    let mut lines = Vec::new();
    let mut start_byte = 0usize;
    let mut start_units = 0usize;
    let mut units = 0usize;
    for (byte, ch) in content.char_indices() {
        if ch == '\n' {
            let stripped = byte > start_byte && content.as_bytes()[byte - 1] == b'\r';
            let text_end_byte = if stripped { byte - 1 } else { byte };
            // 被剥掉的只会是一个 \r，正好一个码元
            let text_end_units = units - (byte - text_end_byte);
            lines.push(SourceLine {
                text: &content[start_byte..text_end_byte],
                start: start_units,
                text_end: text_end_units,
                line_end: units + 1,
                start_byte,
            });
            start_byte = byte + 1;
            start_units = units + 1;
        }
        units += ch.len_utf16();
    }
    // 末行没有换行符：`while (start < content.length)` 决定了以 \n 结尾的内容没有末尾空行
    if start_units < units {
        let stripped = content.len() > start_byte && content.as_bytes()[content.len() - 1] == b'\r';
        let text_end_byte = if stripped {
            content.len() - 1
        } else {
            content.len()
        };
        lines.push(SourceLine {
            text: &content[start_byte..text_end_byte],
            start: start_units,
            text_end: units - (content.len() - text_end_byte),
            line_end: units,
            start_byte,
        });
    }
    lines
}

fn split_needle(needle: &str) -> (Vec<String>, bool) {
    let lf = needle.replace("\r\n", "\n").replace('\r', "\n");
    let trailing_newline = lf.ends_with('\n');
    let body = if trailing_newline {
        &lf[..lf.len() - 1]
    } else {
        &lf[..]
    };
    (
        body.split('\n').map(str::to_owned).collect(),
        trailing_newline,
    )
}

/// `searchLineRun`：多行 oldString 走"整行连续匹配"——只有整块行序列对得上才算命中，
/// 避免半行片段误配。
fn search_line_run(
    content: &str,
    needle: &str,
    level: EditLevel,
    limit: usize,
) -> Vec<LocatedText> {
    let haystack = split_lines_with_offsets(content);
    let (needle_lines, trailing_newline) = split_needle(needle);
    if needle_lines.is_empty() || needle_lines.len() > haystack.len() {
        return Vec::new();
    }
    let needle_keys: Vec<Cow<'_, str>> = needle_lines
        .iter()
        .map(|line| line_key(level, line))
        .collect();
    let haystack_keys: Vec<Cow<'_, str>> = haystack
        .iter()
        .map(|line| line_key(level, line.text))
        .collect();

    let mut hits = Vec::new();
    let mut index = 0usize;
    while index + needle_keys.len() <= haystack.len() {
        let matched = needle_keys
            .iter()
            .enumerate()
            .all(|(offset, key)| haystack_keys[index + offset] == **key);
        if matched {
            let first = &haystack[index];
            let last = &haystack[index + needle_keys.len() - 1];
            hits.push(LocatedText {
                start: first.start,
                end: if trailing_newline {
                    last.line_end
                } else {
                    last.text_end
                },
                ending: ending_at_byte(content, first.start_byte),
                level,
            });
            if hits.len() >= limit {
                break;
            }
        }
        index += 1;
    }
    hits
}

/// `locateAll` 的选项。
#[derive(Debug, Clone, Default)]
pub struct LocateOptions {
    pub levels: Option<Vec<EditLevel>>,
    pub limit: Option<usize>,
}

/// `locateAll`：返回 needle 在 content 中的命中位置（默认只取前两处，用于唯一性判断）。
/// 逐级放宽，某一级一旦命中就停。
pub fn locate_all(content: &str, needle: &str, options: &LocateOptions) -> Vec<LocatedText> {
    if needle.is_empty() {
        return Vec::new();
    }
    let levels = options
        .levels
        .clone()
        .unwrap_or_else(|| LEVEL_ORDER.to_vec());
    let limit = options.limit.unwrap_or(2);
    let multiline = needle.contains('\n');

    for level in levels {
        let hits = if level == EditLevel::Exact {
            search_literal(content, needle, level, limit)
        } else if level == EditLevel::LineEnding {
            if multiline {
                search_flexible_eol(content, needle, limit)
            } else {
                Vec::new()
            }
        } else if multiline {
            search_line_run(content, needle, level, limit)
        } else if level == EditLevel::Unicode {
            search_unicode_flexible(content, needle, limit)
        } else {
            let mut found = Vec::new();
            for candidate in single_line_candidates(needle, level) {
                if candidate.is_empty() || candidate == needle {
                    continue;
                }
                found = search_literal(content, &candidate, level, limit);
                if !found.is_empty() {
                    break;
                }
            }
            found
        };
        if !hits.is_empty() {
            return hits;
        }
    }
    Vec::new()
}

// ---------------------------------------------------------------------------
// 编辑
// ---------------------------------------------------------------------------

/// `applyTextEdit` 的失败原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EditFailure {
    NotFound,
    NotUnique,
}

/// `EditOutcome`：键序与 Node 的对象字面量一致。
#[derive(Debug, Clone, PartialEq)]
pub enum EditOutcome {
    Ok {
        content: String,
        level: EditLevel,
        count: usize,
    },
    Failed {
        reason: EditFailure,
        positions: Vec<usize>,
    },
}

impl Serialize for EditOutcome {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(Some(4))?;
        match self {
            EditOutcome::Ok {
                content,
                level,
                count,
            } => {
                map.serialize_entry("ok", &true)?;
                map.serialize_entry("content", content)?;
                map.serialize_entry("level", level)?;
                map.serialize_entry("count", count)?;
            }
            EditOutcome::Failed { reason, positions } => {
                map.serialize_entry("ok", &false)?;
                map.serialize_entry("reason", reason)?;
                map.serialize_entry("positions", positions)?;
            }
        }
        map.end()
    }
}

/// `applyTextEdit`：唯一替换；替换文本使用命中处的行尾，其余字节不动。
/// `replace_all` 为真时替换全部命中。
pub fn apply_text_edit(
    content: &str,
    old_string: &str,
    new_string: &str,
    replace_all: bool,
) -> EditOutcome {
    let limit = if replace_all { usize::MAX } else { 2 };
    let hits = locate_all(
        content,
        old_string,
        &LocateOptions {
            levels: None,
            limit: Some(limit),
        },
    );
    if hits.is_empty() {
        return EditOutcome::Failed {
            reason: EditFailure::NotFound,
            positions: Vec::new(),
        };
    }
    if !replace_all && hits.len() > 1 {
        return EditOutcome::Failed {
            reason: EditFailure::NotUnique,
            positions: hits.iter().map(|hit| hit.start).collect(),
        };
    }

    // 从后往前替换，前面的偏移才不会漂移。
    // 注意：`hits` 可能是**重叠**的（多行整行匹配时窗口逐行滑动），
    // 第二次替换的偏移是套在**已改过的** `next` 上的——必须逐次在当前串上重新切片，
    // 不能一次性把全部命中换算成原始字节偏移。
    let mut next = content.to_owned();
    for hit in hits.iter().rev() {
        let replacement = force_line_ending(new_string, hit.ending);
        let head = utf16::slice(&next, 0, hit.start);
        let tail = utf16::slice(&next, hit.end, usize::MAX);
        next = head + &replacement + &tail;
    }
    EditOutcome::Ok {
        content: next,
        level: hits[0].level,
        count: hits.len(),
    }
}

/// `lineOfOffset`：字符偏移 → 1 基行号（错误信息里给模型看）。
/// `offset` 是 JS 数值（可能是小数 / NaN），循环条件 `index < end` 等价于取 `ceil(end)`。
pub fn line_of_offset(content: &str, offset: f64) -> usize {
    let end = if offset.is_nan() {
        return 1;
    } else {
        offset.max(0.0).min(utf16_len(content) as f64)
    };
    if end <= 0.0 {
        return 1;
    }
    let end_units = end.ceil() as usize;
    let mut line = 1usize;
    let mut units = 0usize;
    for ch in content.chars() {
        if units >= end_units {
            break;
        }
        if ch == '\n' {
            line += 1;
        }
        units += ch.len_utf16();
    }
    line
}

/// `looksBinary`：只嗅探前 4096 字节里有没有 NUL。
pub fn looks_binary(buffer: &[u8]) -> bool {
    buffer
        .get(..BINARY_SNIFF_BYTES)
        .unwrap_or(buffer)
        .contains(&0)
}

/// `decodeUtf8Strict`：非 UTF-8 返回 `None`，调用方必须拒绝而不是转码——
/// 转码会在写回时永久损坏原内容。
pub fn decode_utf8_strict(buffer: &[u8]) -> Option<String> {
    std::str::from_utf8(buffer).ok().map(str::to_owned)
}

/// `TextFile`：键序与 Node 一致（`bom` / `ending` / `content` / `oversized` / `size`）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TextFile {
    pub bom: bool,
    pub ending: LineEnding,
    /// 不含 BOM 的文本。
    pub content: String,
    /// headOnly 读到的字节数小于实际大小时为 true。
    pub oversized: bool,
    pub size: u64,
    /// 原文件编码；写回时必须沿用。不进线上 JSON（读工具的响应形状是契约）。
    #[serde(default, skip_serializing)]
    pub encoding: TextEncoding,
}

/// `readTextFile` 的失败原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TextFailure {
    Missing,
    Directory,
    Binary,
    NotUtf8,
    TooLarge,
}

/// 文本编码：新文件默认 UTF-8；已有文件按原编码写回，避免把 GBK 源码改坏。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TextEncoding {
    #[default]
    Utf8,
    Gb18030,
}

/// `decodeText`：先严格 UTF-8；失败再按 GB18030 试一次（只认能解出中文的，
/// 避免把 Latin-1 / 二进制误判成 GBK）。`allow_truncated_tail` 给 head-only 读窗口用：
/// 窗口可能切在多字节字符中间，允许回退 1-3 个字节再试。
pub fn decode_text(bytes: &[u8], allow_truncated_tail: bool) -> Option<(String, TextEncoding)> {
    if let Some(text) = decode_utf8_strict(bytes) {
        return Some((text, TextEncoding::Utf8));
    }
    // 截断的多字节 UTF-8 / 代理区 / overlong 是「坏 UTF-8」，不能当 GBK 解出乱码
    if looks_like_broken_utf8(bytes) {
        return None;
    }
    let attempts: &[usize] = if allow_truncated_tail {
        &[0, 1, 2, 3]
    } else {
        &[0]
    };
    for cut in attempts {
        let end = bytes.len().saturating_sub(*cut);
        if end == 0 {
            break;
        }
        let (text, had_errors) = encoding_rs::GB18030.decode_without_bom_handling(&bytes[..end]);
        if had_errors {
            continue;
        }
        if text.chars().any(|ch| {
            matches!(
                ch as u32,
                0x3000..=0x303F | 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xFF00..=0xFFEF
            )
        }) {
            return Some((text.into_owned(), TextEncoding::Gb18030));
        }
    }
    None
}

/// 末尾截断、代理区（ED A0-BF）、overlong（C0/C1 开头）都是坏 UTF-8，
/// 转 GBK 只会得到经典 mojibake，宁可报 not-utf8。
fn looks_like_broken_utf8(bytes: &[u8]) -> bool {
    let error = match std::str::from_utf8(bytes) {
        Ok(_) => return false,
        Err(error) => error,
    };
    if error.error_len().is_none() {
        return true;
    }
    let rest = &bytes[error.valid_up_to()..];
    match rest.first() {
        Some(0xC0 | 0xC1) => true,
        Some(0xED) => rest.get(1).is_some_and(|byte| (0xA0..=0xBF).contains(byte)),
        _ => false,
    }
}

/// 按原编码编码回写；GB18030 编不出的字符会明确报错，不悄悄写坏文件。
pub fn encode_text(text: &str, encoding: TextEncoding) -> Result<Vec<u8>, String> {
    match encoding {
        TextEncoding::Utf8 => Ok(text.as_bytes().to_vec()),
        TextEncoding::Gb18030 => {
            let (bytes, _, had_errors) = encoding_rs::GB18030.encode(text);
            if had_errors {
                Err(
                    "content contains characters that cannot be encoded back to GBK/GB18030; convert the file to UTF-8 first."
                        .to_owned(),
                )
            } else {
                Ok(bytes.into_owned())
            }
        }
    }
}

/// `ReadTextOutcome`。
#[derive(Debug, Clone, PartialEq)]
pub enum ReadTextOutcome {
    Ok { file: TextFile },
    Failed { reason: TextFailure, size: u64 },
}

impl Serialize for ReadTextOutcome {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        match self {
            ReadTextOutcome::Ok { file } => {
                let mut map = serializer.serialize_map(Some(2))?;
                map.serialize_entry("ok", &true)?;
                map.serialize_entry("file", file)?;
                map.end()
            }
            ReadTextOutcome::Failed { reason, size } => {
                let mut map = serializer.serialize_map(Some(3))?;
                map.serialize_entry("ok", &false)?;
                map.serialize_entry("reason", reason)?;
                map.serialize_entry("size", size)?;
                map.end()
            }
        }
    }
}

/// `shapeForWrite`：write_file 实际落盘的文本——沿用已存在文件的行尾与 BOM，
/// 新建文件按内容原样。
pub fn shape_for_write(content: &str, existing: Option<&TextFile>) -> String {
    let Some(existing) = existing else {
        return content.to_owned();
    };
    with_bom(&force_line_ending(content, existing.ending), existing.bom)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn locate(content: &str, needle: &str) -> Vec<LocatedText> {
        locate_all(content, needle, &LocateOptions::default())
    }

    #[test]
    fn line_endings_are_detected_and_forced() {
        assert_eq!(detect_line_ending("a\nb"), LineEnding::Lf);
        assert_eq!(detect_line_ending("a\r\nb"), LineEnding::Crlf);
        assert_eq!(detect_line_ending("a\rb"), LineEnding::Lf);
        assert_eq!(
            force_line_ending("a\r\nb\rc\n", LineEnding::Lf),
            "a\nb\nc\n"
        );
        assert_eq!(
            force_line_ending("a\r\nb\rc\n", LineEnding::Crlf),
            "a\r\nb\r\nc\r\n"
        );
        assert_eq!(with_bom("x", true), "\u{FEFF}x");
        assert_eq!(with_bom("x", false), "x");
    }

    #[test]
    fn level_labels_are_verbatim() {
        assert_eq!(level_label(EditLevel::Exact), "exact match");
        assert_eq!(
            level_label(EditLevel::LineEnding),
            "line endings normalized"
        );
        assert_eq!(
            level_label(EditLevel::LineNumberPrefix),
            "line-number prefix stripped"
        );
        assert_eq!(
            level_label(EditLevel::Rstrip),
            "trailing whitespace ignored"
        );
        assert_eq!(level_label(EditLevel::Trim), "indentation ignored");
        assert_eq!(level_label(EditLevel::Unicode), "quotes/dashes normalized");
    }

    #[test]
    fn exact_hit_wins_over_looser_levels() {
        let hits = locate("let a = 1;\nlet a = 1;\n", "let a = 1;");
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].level, EditLevel::Exact);
        assert_eq!(hits[0].start, 0);
        assert_eq!(hits[0].end, 10);
    }

    #[test]
    fn flexible_eol_keeps_the_original_offsets() {
        let hits = locate("a\r\nb\r\nc", "a\nb");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].level, EditLevel::LineEnding);
        assert_eq!((hits[0].start, hits[0].end), (0, 4));
        assert_eq!(hits[0].ending, LineEnding::Crlf);
    }

    #[test]
    fn line_run_windows_may_overlap() {
        // 行尾空格让 exact / line-ending 都落空，落到 line-number-prefix 的整行匹配
        let hits = locate("a \na \na \n", "a\na");
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].level, EditLevel::LineNumberPrefix);
        assert_eq!((hits[0].start, hits[0].end), (0, 5));
        assert_eq!((hits[1].start, hits[1].end), (3, 8));
    }

    #[test]
    fn overlapping_replace_all_reproduces_the_shifted_second_slice() {
        // Node 从后往前替换，第二次的偏移套在已改过的串上：结果只有一个 "X"
        let outcome = apply_text_edit("a \na \na \n", "a\na", "X", true);
        assert_eq!(
            outcome,
            EditOutcome::Ok {
                content: "X".to_owned(),
                level: EditLevel::LineNumberPrefix,
                count: 2,
            }
        );
    }

    #[test]
    fn unicode_level_matches_curly_quotes_at_real_offsets() {
        let hits = locate("say \u{201C}hi\u{201D}", "say \"hi\"");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].level, EditLevel::Unicode);
        // 弯引号各占一个码元：s a y 空格 “ h i ” = 8
        assert_eq!((hits[0].start, hits[0].end), (0, 8));
    }

    #[test]
    fn not_unique_reports_every_start() {
        let outcome = apply_text_edit("x\nx\n", "x", "y", false);
        assert_eq!(
            outcome,
            EditOutcome::Failed {
                reason: EditFailure::NotUnique,
                positions: vec![0, 2],
            }
        );
    }

    #[test]
    fn offsets_are_utf16_code_units() {
        let hits = locate("😀ab", "ab");
        assert_eq!(hits[0].start, 2);
        assert_eq!(hits[0].end, 4);
        let outcome = apply_text_edit("😀ab", "ab", "中", false);
        assert_eq!(
            outcome,
            EditOutcome::Ok {
                content: "😀中".to_owned(),
                level: EditLevel::Exact,
                count: 1,
            }
        );
    }

    #[test]
    fn line_numbers_count_newlines_before_the_offset() {
        assert_eq!(line_of_offset("a\nb\nc", 0.0), 1);
        assert_eq!(line_of_offset("a\nb\nc", 1.0), 1);
        assert_eq!(line_of_offset("a\nb\nc", 2.0), 2);
        assert_eq!(line_of_offset("a\nb\nc", 99.0), 3);
        assert_eq!(line_of_offset("a\nb\nc", -5.0), 1);
        assert_eq!(line_of_offset("a\nb\nc", f64::NAN), 1);
    }

    #[test]
    fn binary_sniff_only_looks_at_the_first_window() {
        assert!(!looks_binary(b"plain"));
        assert!(looks_binary(b"a\0b"));
        let mut late = vec![b'a'; 5000];
        late[4096] = 0;
        assert!(!looks_binary(&late));
        let mut edge = vec![b'a'; 5000];
        edge[4095] = 0;
        assert!(looks_binary(&edge));
    }

    #[test]
    fn strict_decode_rejects_invalid_utf8_and_keeps_the_bom() {
        assert_eq!(decode_utf8_strict(b"ok").as_deref(), Some("ok"));
        assert_eq!(decode_utf8_strict(b"").as_deref(), Some(""));
        assert_eq!(
            decode_utf8_strict(&[0xEF, 0xBB, 0xBF, b'a']).as_deref(),
            Some("\u{FEFF}a")
        );
        assert!(decode_utf8_strict(&[0xFF]).is_none());
        assert!(decode_utf8_strict(&[0xED, 0xA0, 0x80]).is_none());
    }

    #[test]
    fn shape_for_write_restores_ending_and_bom() {
        let existing = TextFile {
            bom: true,
            ending: LineEnding::Crlf,
            content: "a\r\nb".to_owned(),
            oversized: false,
            size: 4,
            encoding: TextEncoding::Utf8,
        };
        assert_eq!(
            shape_for_write("x\ny\n", Some(&existing)),
            "\u{FEFF}x\r\ny\r\n"
        );
        assert_eq!(shape_for_write("x\ny\n", None), "x\ny\n");
    }
}
