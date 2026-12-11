//! 跨会话持久记忆：与 `src/agent/memory.ts` 逐条对齐。
//!
//! 两层范围：user = `<home>/.meowcode/memory/`，project = `<workspace>/.meowcode/memory/`。
//! `MEMORY.md` 只是派生索引；单事实文件的 frontmatter 才是 description 的真相源，
//! 手工编辑或未登记索引的文件会在 [`list_memories`] 里并入，不会丢。
//!
//! 这里没有缓存：Node 端每次请求都重读磁盘，路由层也没有缓存，两边一致。

use std::collections::HashSet;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::history::iso_string;
use crate::js::{is_js_space, mtime_date_ms, to_lower_js, trim_js};
use meow_protocol::MemoryItem;

pub const MEMORY_INDEX_NAME: &str = "MEMORY.md";

/// 记忆分类（ZCode 同款分类学）。只用于 frontmatter 的 `type` 字段校验。
const MEMORY_TYPES: [&str; 4] = ["user", "feedback", "project", "reference"];

/// 索引行里 description 折叠后的上限（JS 的 `.slice(0, 200)`，按 UTF-16 码元计）。
const MAX_INDEX_DESCRIPTION_UNITS: usize = 200;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemoryScope {
    User,
    Project,
}

impl MemoryScope {
    /// `parseMemoryScopeParam`：只有精确的 `"user"` / `"project"` 才认，其余（含缺省）都是 None。
    pub fn parse(value: Option<&str>) -> Option<Self> {
        match value {
            Some("user") => Some(Self::User),
            Some("project") => Some(Self::Project),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Project => "project",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MemoryEntry {
    pub name: String,
    pub description: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MemoryRecord {
    pub name: String,
    pub description: String,
    pub created: Option<String>,
    /// 文件原文（含 frontmatter），模型与 UI 编辑都以它为准。
    pub raw: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MemoryFileFields {
    pub description: Option<String>,
    pub created: Option<String>,
    pub kind: Option<String>,
}

// ---------------------------------------------------------------------------
// 路径与名字
// ---------------------------------------------------------------------------

/// 记忆名：小写 kebab-case，1–64 字符，首尾必须是字母数字。
///
/// Windows 文件系统大小写不敏感：`memory` 会撞 `MEMORY.md`，必须拒绝。名字只可能由
/// `[a-z0-9-]` 组成，所以按字节判断即可，`toLowerCase()` 那层判断等价于 `== "memory"`。
pub fn is_valid_memory_name(name: &str) -> bool {
    if name.is_empty() || name.len() > 64 || name == "memory" {
        return false;
    }
    let bytes = name.as_bytes();
    let alnum = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    alnum(bytes[0]) && alnum(bytes[bytes.len() - 1]) && bytes.iter().all(|&b| alnum(b) || b == b'-')
}

/// user 层只看 `home_dir`，project 层只看 `workspace`——与 `memoryDirFor` 一样。
pub fn memory_dir_for(scope: MemoryScope, workspace: &Path, home_dir: &Path) -> PathBuf {
    match scope {
        MemoryScope::User => home_dir.join(".meowcode").join("memory"),
        MemoryScope::Project => workspace.join(".meowcode").join("memory"),
    }
}

fn memory_file_path(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!("{name}.md"))
}

// ---------------------------------------------------------------------------
// 索引解析与维护
// ---------------------------------------------------------------------------

fn skip_js_space(text: &str) -> &str {
    text.trim_start_matches(is_js_space)
}

fn skip_js_space_at_least_one(text: &str) -> Option<&str> {
    let rest = skip_js_space(text);
    (rest.len() < text.len()).then_some(rest)
}

/// `[a-z0-9][a-z0-9-]*`，贪婪。后面必须紧跟 `.md` 或空白，而 `.` 与空白都不在字符集里，
/// 所以不需要回溯。
fn take_index_name(text: &str) -> Option<(&str, &str)> {
    let bytes = text.as_bytes();
    let alnum = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    if bytes.first().is_none_or(|&b| !alnum(b)) {
        return None;
    }
    let mut end = 1;
    while end < bytes.len() && (alnum(bytes[end]) || bytes[end] == b'-') {
        end += 1;
    }
    Some((&text[..end], &text[end..]))
}

/// 规范格式：`- [name](name.md) — description`（方括号里的文本仅展示用，名字取链接目标）。
///
/// 对应 `/^[-*]\s*\[[^\]]*\]\(([a-z0-9][a-z0-9-]*)\.md\)\s*(?:—\s*(.*))?$/`。
fn parse_canonical_index_line(text: &str) -> Option<MemoryEntry> {
    let rest = text.strip_prefix(['-', '*'])?;
    let rest = skip_js_space(rest).strip_prefix('[')?;
    // `[^\]]*`：到第一个 `]` 为止
    let close = rest.find(']')?;
    let rest = rest[close + 1..].strip_prefix('(')?;
    let (name, rest) = take_index_name(rest)?;
    let rest = skip_js_space(rest.strip_prefix(".md)")?);
    if rest.is_empty() {
        return Some(MemoryEntry {
            name: name.to_owned(),
            description: String::new(),
        });
    }
    let rest = trim_js(rest.strip_prefix('\u{2014}')?);
    Some(MemoryEntry {
        name: name.to_owned(),
        description: rest.to_owned(),
    })
}

/// 手写格式：`- name — description`（分隔符必须有，否则正文歧义）。
///
/// 对应 `/^[-*]\s*([a-z0-9][a-z0-9-]*)(?:\.md)?\s+—\s+(.*)$/`。
fn parse_manual_index_line(text: &str) -> Option<MemoryEntry> {
    let rest = skip_js_space(text.strip_prefix(['-', '*'])?);
    let (name, rest) = take_index_name(rest)?;
    let rest = rest.strip_prefix(".md").unwrap_or(rest);
    let rest = skip_js_space_at_least_one(rest)?.strip_prefix('\u{2014}')?;
    let rest = skip_js_space_at_least_one(rest)?;
    Some(MemoryEntry {
        name: name.to_owned(),
        description: trim_js(rest).to_owned(),
    })
}

/// 解析单行索引；非条目行（标题、注释、空行）返回 None，重写索引时原样保留。
pub fn parse_memory_index_line(line: &str) -> Option<MemoryEntry> {
    let trimmed = trim_js(line);
    parse_canonical_index_line(trimmed).or_else(|| parse_manual_index_line(trimmed))
}

/// `text.split(/\r?\n/)`。
fn split_lines_js(text: &str) -> impl Iterator<Item = &str> {
    text.split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
}

pub fn parse_memory_index(text: &str) -> Vec<MemoryEntry> {
    split_lines_js(text)
        .filter_map(parse_memory_index_line)
        .collect()
}

pub fn render_index_entry(entry: &MemoryEntry) -> String {
    let description = trim_js(&entry.description);
    if description.is_empty() {
        format!("- [{}]({}.md)", entry.name, entry.name)
    } else {
        format!(
            "- [{}]({}.md) \u{2014} {description}",
            entry.name, entry.name
        )
    }
}

fn read_text_if_exists(file: &Path) -> Option<String> {
    fs::read_to_string(file).ok()
}

/// 索引条目列表（不读单事实文件）：索引行优先，目录里未登记的 `*.md` 并入尾部。
/// 索引与文件系统都不可用时返回空列表——记忆缺失不应阻断对话。
pub fn list_memories(dir: &Path) -> Vec<MemoryEntry> {
    let mut entries: Vec<MemoryEntry> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    if let Some(index_text) = read_text_if_exists(&dir.join(MEMORY_INDEX_NAME)) {
        for entry in parse_memory_index(&index_text) {
            if !seen.insert(entry.name.clone()) {
                continue;
            }
            entries.push(entry);
        }
    }
    let Ok(read_dir) = fs::read_dir(dir) else {
        return entries;
    };
    let mut files: Vec<String> = read_dir
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    // `Array.prototype.sort()` 默认按 UTF-16 码元序，不是字节序。
    files.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
    for file in files {
        let lower = to_lower_js(&file);
        if !lower.ends_with(".md") || lower == "memory.md" {
            continue;
        }
        let name = &file[..file.len() - 3];
        if seen.contains(name) || !is_valid_memory_name(name) {
            continue;
        }
        seen.insert(name.to_owned());
        entries.push(MemoryEntry {
            name: name.to_owned(),
            description: String::new(),
        });
    }
    entries
}

/// 带文件元数据的完整列表（管理 UI 用）；单个文件读失败不拖垮整表。
pub fn list_memory_items(dir: &Path) -> Vec<MemoryItem> {
    list_memories(dir)
        .into_iter()
        .map(|entry| {
            let file = memory_file_path(dir, &entry.name);
            let (Ok(raw), Ok(metadata)) = (fs::read_to_string(&file), fs::metadata(&file)) else {
                return MemoryItem {
                    name: entry.name,
                    description: entry.description,
                    created: None,
                    mtime: None,
                };
            };
            let fields = parse_memory_file(&raw);
            MemoryItem {
                name: entry.name,
                description: fields.description.unwrap_or(entry.description),
                created: fields.created,
                mtime: mtime_date_ms(&metadata).and_then(iso_string),
            }
        })
        .collect()
}

// ---------------------------------------------------------------------------
// 单事实文件
// ---------------------------------------------------------------------------

/// 解析 frontmatter 里的 description / created / type；没有 frontmatter 就全为 None。
pub fn parse_memory_file(raw: &str) -> MemoryFileFields {
    let mut fields = MemoryFileFields::default();
    if !raw.starts_with("---") {
        return fields;
    }
    // 第 0 行是开头 `---`，扫描到闭合 `---` 为止；body 里的 `---` 不参与。
    for line in split_lines_js(raw).skip(1) {
        if trim_js(line) == "---" {
            return fields;
        }
        let Some(colon) = line.find(':') else {
            continue;
        };
        if colon == 0 {
            continue;
        }
        let key = to_lower_js(trim_js(&line[..colon]));
        if key != "description" && key != "created" && key != "type" {
            continue;
        }
        let mut value = trim_js(&line[colon + 1..]);
        let quoted = value.len() >= 2
            && ((value.starts_with('"') && value.ends_with('"'))
                || (value.starts_with('\'') && value.ends_with('\'')));
        if quoted {
            value = &value[1..value.len() - 1];
        }
        match key.as_str() {
            "description" => fields.description = Some(value.to_owned()),
            "created" => fields.created = Some(value.to_owned()),
            // type 只认四个已知分类，其余值按「没写」处理。
            _ if MEMORY_TYPES.contains(&value) => fields.kind = Some(value.to_owned()),
            _ => {}
        }
    }
    fields
}

pub fn read_memory(dir: &Path, name: &str) -> Option<MemoryRecord> {
    if !is_valid_memory_name(name) {
        return None;
    }
    let raw = read_text_if_exists(&memory_file_path(dir, name))?;
    let fields = parse_memory_file(&raw);
    Some(MemoryRecord {
        name: name.to_owned(),
        description: fields.description.unwrap_or_default(),
        created: fields.created,
        raw,
    })
}

/// 首行 description 折叠成单行（索引行不能断行）。
fn single_line_description(description: &str) -> String {
    let mut folded = String::with_capacity(description.len());
    let mut in_space = false;
    for c in description.chars() {
        if is_js_space(c) {
            in_space = true;
            continue;
        }
        if in_space && !folded.is_empty() {
            folded.push(' ');
        }
        in_space = false;
        folded.push(c);
    }
    // `.slice(0, 200)` 按 UTF-16 码元计；代理对被边界切开时整字符丢弃（与 Node 差一个码元）。
    truncate_utf16(trim_js(&folded), MAX_INDEX_DESCRIPTION_UNITS).to_owned()
}

fn truncate_utf16(text: &str, max_units: usize) -> &str {
    let mut units = 0;
    for (index, c) in text.char_indices() {
        let width = c.len_utf16();
        if units + width > max_units {
            return &text[..index];
        }
        units += width;
    }
    text
}

/// 写入单事实文件原文并同步索引（description 以 frontmatter 为准）。
/// 无 frontmatter 的原文也允许写（管理 UI 手工编辑），索引条目不带描述。
pub fn write_memory_file(dir: &Path, name: &str, raw: &str) -> std::io::Result<()> {
    if !is_valid_memory_name(name) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!(
                "Invalid memory name \"{name}\": use lowercase kebab-case (letters, digits, hyphens), up to 64 characters."
            ),
        ));
    }
    fs::create_dir_all(dir)?;
    let text = if raw.ends_with('\n') {
        raw.to_owned()
    } else {
        format!("{raw}\n")
    };
    write_text_atomic(&memory_file_path(dir, name), &text)?;
    let fields = parse_memory_file(raw);
    let description = fields
        .description
        .map(|value| single_line_description(&value))
        .unwrap_or_default();
    upsert_index_entry(dir, name, &description)
}

/// 删除文件并清掉索引行；两者都不存在返回 false。
pub fn delete_memory(dir: &Path, name: &str) -> std::io::Result<bool> {
    if !is_valid_memory_name(name) {
        return Ok(false);
    }
    let removed = fs::remove_file(memory_file_path(dir, name)).is_ok();
    let index_changed = remove_index_entry(dir, name)?;
    Ok(removed || index_changed)
}

/// 清空一层记忆：删除索引与本层所有可识别的记忆文件。
/// 只处理 [`list_memories`] 能识别的条目，避免误删目录里的其它文件。
pub fn clear_memories(dir: &Path) -> std::io::Result<usize> {
    let entries = list_memories(dir);
    for entry in &entries {
        remove_file_ignoring_not_found(&memory_file_path(dir, &entry.name))?;
    }
    remove_file_ignoring_not_found(&dir.join(MEMORY_INDEX_NAME))?;
    Ok(entries.len())
}

fn remove_file_ignoring_not_found(file: &Path) -> std::io::Result<()> {
    match fs::remove_file(file) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

// ---------------------------------------------------------------------------
// MEMORY.md 重写（保留非条目行；同名多行去重为一行）
// ---------------------------------------------------------------------------

/// `out.join("\n").replace(/\n+$/, "").concat("\n")`：剥掉全部尾随空行后补一个换行。
fn render_index_text(lines: &[String]) -> String {
    let joined = lines.join("\n");
    format!("{}\n", joined.trim_end_matches('\n'))
}

fn upsert_index_entry(dir: &Path, name: &str, description: &str) -> std::io::Result<()> {
    let index_path = dir.join(MEMORY_INDEX_NAME);
    let existing = read_text_if_exists(&index_path).unwrap_or_default();
    let line = render_index_entry(&MemoryEntry {
        name: name.to_owned(),
        description: description.to_owned(),
    });
    let mut out: Vec<String> = Vec::new();
    let mut replaced = false;
    for raw in split_lines_js(&existing) {
        if parse_memory_index_line(raw).is_some_and(|entry| entry.name == name) {
            if !replaced {
                out.push(line.clone());
                replaced = true;
            }
            continue;
        }
        out.push(raw.to_owned());
    }
    if !replaced {
        out.push(line);
    }
    write_text_atomic(&index_path, &render_index_text(&out))
}

fn remove_index_entry(dir: &Path, name: &str) -> std::io::Result<bool> {
    let index_path = dir.join(MEMORY_INDEX_NAME);
    let Some(existing) = read_text_if_exists(&index_path) else {
        return Ok(false);
    };
    let mut out: Vec<String> = Vec::new();
    let mut removed = false;
    for raw in split_lines_js(&existing) {
        if parse_memory_index_line(raw).is_some_and(|entry| entry.name == name) {
            removed = true;
            continue;
        }
        out.push(raw.to_owned());
    }
    if !removed {
        return Ok(false);
    }
    write_text_atomic(&index_path, &render_index_text(&out))?;
    Ok(true)
}

// ---------------------------------------------------------------------------
// 原子写
// ---------------------------------------------------------------------------

/// 与 `writeTextAtomic` 同策略：同目录 tmp + fsync + rename。
/// Windows 上杀毒/索引器会短暂锁住目标，rename 失败时退避重试。
/// 目录 fsync 故意不做：Windows 上会失败，也不通用。
fn write_text_atomic(file_path: &Path, text: &str) -> std::io::Result<()> {
    if let Some(directory) = file_path.parent() {
        fs::create_dir_all(directory)?;
    }
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.subsec_nanos())
        .unwrap_or_default();
    let tmp_path = file_path.with_extension(format!("{}.{unique:x}.tmp", std::process::id()));
    {
        let mut handle = fs::File::create(&tmp_path)?;
        handle.write_all(text.as_bytes())?;
        handle.sync_data()?;
    }
    for attempt in 0..=5u64 {
        match fs::rename(&tmp_path, file_path) {
            Ok(()) => return Ok(()),
            Err(error) if cfg!(windows) && attempt < 5 && is_retryable_rename(&error) => {
                std::thread::sleep(Duration::from_millis(20 * (attempt + 1)));
            }
            Err(error) => {
                let _ = fs::remove_file(&tmp_path);
                return Err(error);
            }
        }
    }
    let _ = fs::remove_file(&tmp_path);
    Err(std::io::Error::other("rename kept failing"))
}

/// `EPERM` / `EACCES` / `EBUSY`：Windows 上临时锁文件的三种典型错误。
fn is_retryable_rename(error: &std::io::Error) -> bool {
    matches!(error.kind(), std::io::ErrorKind::PermissionDenied)
        || matches!(error.raw_os_error(), Some(5) | Some(32))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("meow-memory-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn memory_names_are_lowercase_kebab_case_and_never_collide_with_the_index() {
        assert!(is_valid_memory_name("a"));
        assert!(is_valid_memory_name("user-profile"));
        assert!(is_valid_memory_name(&"a".repeat(64)));
        assert!(!is_valid_memory_name(&"a".repeat(65)));
        assert!(!is_valid_memory_name(""));
        assert!(!is_valid_memory_name("-lead"));
        assert!(!is_valid_memory_name("trail-"));
        assert!(!is_valid_memory_name("Upper"));
        assert!(!is_valid_memory_name("with_underscore"));
        assert!(!is_valid_memory_name("with.dot"));
        // MEMORY.md 的大小写不敏感冲突
        assert!(!is_valid_memory_name("memory"));
        assert!(!is_valid_memory_name("MEMORY"));
    }

    #[test]
    fn scope_only_accepts_the_two_exact_values() {
        assert_eq!(MemoryScope::parse(Some("user")), Some(MemoryScope::User));
        assert_eq!(
            MemoryScope::parse(Some("project")),
            Some(MemoryScope::Project)
        );
        assert_eq!(MemoryScope::parse(Some("User")), None);
        assert_eq!(MemoryScope::parse(Some("")), None);
        assert_eq!(MemoryScope::parse(None), None);
    }

    #[test]
    fn canonical_index_lines_take_the_name_from_the_link_target() {
        let entry = parse_memory_index_line("- [展示名](real-name.md) — 一句话钩子").unwrap();
        assert_eq!(entry.name, "real-name");
        assert_eq!(entry.description, "一句话钩子");
        // 没有描述时也认
        let bare = parse_memory_index_line("* [x](bare.md)").unwrap();
        assert_eq!(
            (bare.name.as_str(), bare.description.as_str()),
            ("bare", "")
        );
        // 链接目标不是 .md 就不算条目
        assert!(parse_memory_index_line("- [x](y.txt) — d").is_none());
    }

    #[test]
    fn manual_index_lines_need_the_em_dash_separator() {
        let entry = parse_memory_index_line("- user-profile — 钩子").unwrap();
        assert_eq!(
            (entry.name.as_str(), entry.description.as_str()),
            ("user-profile", "钩子")
        );
        let with_ext = parse_memory_index_line("- user-profile.md — 钩子").unwrap();
        assert_eq!(with_ext.name, "user-profile");
        // 没有分隔符：正文有歧义，不认
        assert!(parse_memory_index_line("- user-profile 钩子").is_none());
    }

    #[test]
    fn non_entry_lines_are_left_alone() {
        for line in ["", "# 标题", "<!-- 注释 -->", "普通正文"] {
            assert!(parse_memory_index_line(line).is_none(), "{line:?}");
        }
    }

    #[test]
    fn index_round_trips_through_render() {
        let entry = MemoryEntry {
            name: "a-b".to_owned(),
            description: "  desc  ".to_owned(),
        };
        assert_eq!(render_index_entry(&entry), "- [a-b](a-b.md) \u{2014} desc");
        assert_eq!(
            parse_memory_index_line(&render_index_entry(&entry)).unwrap(),
            MemoryEntry {
                name: "a-b".to_owned(),
                description: "desc".to_owned(),
            }
        );
        let bare = MemoryEntry {
            name: "a-b".to_owned(),
            description: String::new(),
        };
        assert_eq!(render_index_entry(&bare), "- [a-b](a-b.md)");
    }

    #[test]
    fn frontmatter_fields_are_parsed_and_body_dashes_ignored() {
        let raw = "---\ndescription: \"带引号\"\ntype: feedback\ncreated: 2026-01-02\n---\n\n正文\n---\ndescription: 不算\n";
        let fields = parse_memory_file(raw);
        assert_eq!(fields.description.as_deref(), Some("带引号"));
        assert_eq!(fields.kind.as_deref(), Some("feedback"));
        assert_eq!(fields.created.as_deref(), Some("2026-01-02"));

        // 没有 frontmatter
        assert_eq!(parse_memory_file("正文"), MemoryFileFields::default());
        // 未知 type 不认
        assert_eq!(parse_memory_file("---\ntype: nope\n---\n").kind, None);
    }

    #[test]
    fn listing_merges_index_entries_with_unregistered_files() {
        let dir = temp_dir("list");
        fs::write(
            dir.join(MEMORY_INDEX_NAME),
            "# 记忆\n- [indexed](indexed.md) — 来自索引\n- [indexed](indexed.md) — 重复行\n",
        )
        .unwrap();
        fs::write(dir.join("indexed.md"), "---\ndescription: 来自文件\n---\n").unwrap();
        // 未登记的文件并入尾部，描述为空
        fs::write(dir.join("orphan.md"), "没有 frontmatter").unwrap();
        // 不合法的名字与索引本身都不进列表
        fs::write(dir.join("Bad Name.md"), "x").unwrap();

        let entries = list_memories(&dir);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].name, "indexed");
        assert_eq!(entries[0].description, "来自索引");
        assert_eq!(entries[1].name, "orphan");
        assert_eq!(entries[1].description, "");

        // 带元数据时 description 以 frontmatter 为准
        let items = list_memory_items(&dir);
        assert_eq!(items[0].description, "来自文件");
        assert!(items[0].mtime.is_some());
        // orphan 没有 frontmatter：created 为空，description 回落到索引里的空串
        assert_eq!(items[1].created, None);
        assert_eq!(items[1].description, "");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_directory_lists_nothing_instead_of_failing() {
        let dir = temp_dir("missing");
        fs::remove_dir_all(&dir).unwrap();
        assert!(list_memories(&dir).is_empty());
        assert!(list_memory_items(&dir).is_empty());
    }

    #[test]
    fn write_syncs_the_index_and_appends_a_trailing_newline() {
        let dir = temp_dir("write");
        write_memory_file(&dir, "note", "---\ndescription: 一句话\n---\n正文").unwrap();
        // 原文没有结尾换行时补一个
        let raw = fs::read_to_string(dir.join("note.md")).unwrap();
        assert!(raw.ends_with("正文\n"));
        // 索引文件还不存在：`"".split(/\r?\n/)` 得到 `[""]`，所以首行是空行，
        // join 出来带一个前导换行——Node 也是这样
        assert_eq!(
            fs::read_to_string(dir.join(MEMORY_INDEX_NAME)).unwrap(),
            "\n- [note](note.md) \u{2014} 一句话\n"
        );

        // 再次写入同名条目：索引替换而不是追加
        write_memory_file(&dir, "note", "---\ndescription: 改过了\n---\n正文").unwrap();
        assert_eq!(
            fs::read_to_string(dir.join(MEMORY_INDEX_NAME)).unwrap(),
            "\n- [note](note.md) \u{2014} 改过了\n"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn index_rewrites_preserve_non_entry_lines() {
        let dir = temp_dir("preserve");
        fs::write(
            dir.join(MEMORY_INDEX_NAME),
            "# 标题\n\n- [a](a.md) — 甲\n\n结尾说明\n",
        )
        .unwrap();
        write_memory_file(&dir, "b", "---\ndescription: 乙\n---\n").unwrap();
        let text = fs::read_to_string(dir.join(MEMORY_INDEX_NAME)).unwrap();
        // 原文末尾的空行在 join 后变成两个换行，新条目跟在后面
        assert_eq!(
            text,
            "# 标题\n\n- [a](a.md) \u{2014} 甲\n\n结尾说明\n\n- [b](b.md) \u{2014} 乙\n"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn description_is_folded_to_one_line_and_capped() {
        let dir = temp_dir("fold");
        // frontmatter 是逐行解析的：换行会截断取值，所以折叠只处理行内的空白
        write_memory_file(
            &dir,
            "multi",
            "---\ndescription: 第一行\t第二行   第三行\n---\n",
        )
        .unwrap();
        assert_eq!(
            fs::read_to_string(dir.join(MEMORY_INDEX_NAME)).unwrap(),
            "\n- [multi](multi.md) \u{2014} 第一行 第二行 第三行\n"
        );

        let long = "x".repeat(500);
        write_memory_file(&dir, "long", &format!("---\ndescription: {long}\n---\n")).unwrap();
        let index = fs::read_to_string(dir.join(MEMORY_INDEX_NAME)).unwrap();
        let rendered = index.lines().find(|line| line.contains("[long]")).unwrap();
        assert_eq!(rendered.len(), "- [long](long.md) \u{2014} ".len() + 200);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn delete_removes_file_and_index_line_and_reports_whether_anything_changed() {
        let dir = temp_dir("delete");
        write_memory_file(&dir, "gone", "---\ndescription: d\n---\n").unwrap();
        assert!(delete_memory(&dir, "gone").unwrap());
        assert!(!dir.join("gone.md").exists());
        assert_eq!(
            fs::read_to_string(dir.join(MEMORY_INDEX_NAME)).unwrap(),
            "\n"
        );
        // 都没有了：false
        assert!(!delete_memory(&dir, "gone").unwrap());
        // 非法名字直接 false，不碰磁盘
        assert!(!delete_memory(&dir, "Bad Name").unwrap());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn clear_only_removes_recognisable_entries() {
        let dir = temp_dir("clear");
        fs::write(
            dir.join(MEMORY_INDEX_NAME),
            "- [a](a.md) — 甲\n- [b](b.md) — 乙\n",
        )
        .unwrap();
        fs::write(dir.join("a.md"), "x").unwrap();
        fs::write(dir.join("b.md"), "x").unwrap();
        fs::write(dir.join("not-a-memory.txt"), "保留我").unwrap();

        assert_eq!(clear_memories(&dir).unwrap(), 2);
        assert!(!dir.join("a.md").exists());
        assert!(!dir.join("b.md").exists());
        assert!(!dir.join(MEMORY_INDEX_NAME).exists());
        assert!(dir.join("not-a-memory.txt").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_memory_rejects_invalid_names_and_missing_files() {
        let dir = temp_dir("read");
        write_memory_file(
            &dir,
            "ok",
            "---\ndescription: d\ncreated: 2026-01-02\n---\n正文",
        )
        .unwrap();
        let record = read_memory(&dir, "ok").unwrap();
        assert_eq!(record.name, "ok");
        assert_eq!(record.description, "d");
        assert_eq!(record.created.as_deref(), Some("2026-01-02"));
        assert!(record.raw.contains("正文"));

        assert!(read_memory(&dir, "missing").is_none());
        assert!(read_memory(&dir, "Bad Name").is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn writing_an_invalid_name_is_an_error_not_a_silent_write() {
        let dir = temp_dir("invalid");
        assert!(write_memory_file(&dir, "Bad Name", "x").is_err());
        assert!(!dir.join("Bad Name.md").exists());
        let _ = fs::remove_dir_all(&dir);
    }
}
