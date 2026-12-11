//! 项目规则：`<workspace>/.meowcode/rules/<name>.md`，每个文件一条规则。
//!
//! 与 `src/agent/rules.ts` 的 `listRules` / `readRule` / `writeRule` / `deleteRule` 对齐。
//! 读两条是 P1 的目标；写两条（`PUT` / `DELETE /rules/file`）落盘之后要失效 Node runtime 的
//! 指令缓存，那件事由 meow-server 的跨进程钩子帧做——合并语义留在 Rust，Node 只执行
//! `invalidateInstructions()`。
//!
//! 边界靠 [`crate::paths::resolve_within_workspace`]：`.meowcode/rules` 可能是指向工作区外的
//! junction，名字校验挡得住 `..`、挡不住这个。

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::paths::resolve_within_workspace;
use meow_protocol::{RuleRecord, RuleSummary};

/// `RULES_DIR`：相对工作区的目录。
const RULES_DIR: [&str; 2] = [".meowcode", "rules"];

/// 标题取第一个 Markdown 标题，折叠后按 UTF-16 码元截到这个长度。
const MAX_TITLE_UNITS: usize = 120;

/// `MAX_RULE_BYTES`：单条规则原文的字节上限（`Buffer.byteLength(content, "utf8")`）。
pub const MAX_RULE_BYTES: usize = 64 * 1024;

/// `writeRule` 抛出的名字错误（路由自己先拦一层，走到这里说明调用方没校验）。
pub const INVALID_RULE_NAME_MESSAGE: &str =
    "Rule names are lowercase kebab-case (letters, digits, hyphens).";

/// 规则名：小写 kebab-case，1–64 字符，首尾必须是字母数字。
///
/// 与记忆名同形，但**不**额外拒绝 `memory`——规则目录里没有索引文件会撞名。
pub fn is_valid_rule_name(name: &str) -> bool {
    if name.is_empty() || name.len() > 64 {
        return false;
    }
    let bytes = name.as_bytes();
    let alnum = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    alnum(bytes[0]) && alnum(bytes[bytes.len() - 1]) && bytes.iter().all(|&b| alnum(b) || b == b'-')
}

fn rules_dir_relative() -> PathBuf {
    RULES_DIR.iter().collect()
}

fn rule_file_relative(name: &str) -> PathBuf {
    rules_dir_relative().join(format!("{name}.md"))
}

/// `text.split(/\r?\n/)`。
fn split_lines_js(text: &str) -> impl Iterator<Item = &str> {
    text.split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
}

/// 第一个 Markdown 标题（`#` 到 `######`，后跟至少一个空白）；没有就用文件名。
///
/// 对应 `/^#{1,6}\s+(.+?)\s*$/` 作用在 `line.trim()` 上。惰性捕获 + `\s*$` 的效果是：
/// 标题内部的空白原样保留，只吃掉尾部空白——而 `line.trim()` 已经去掉了尾部空白，
/// 所以捕获就是「井号与空白之后的全部内容」。
fn rule_title(name: &str, content: &str) -> String {
    for line in split_lines_js(content) {
        let trimmed = crate::js::trim_js(line);
        let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
        if !(1..=6).contains(&hashes) {
            continue;
        }
        let rest = &trimmed[hashes..];
        // `\s+`：井号后必须至少一个 JS 空白，否则不算标题（`#######` 七个井号也在这里被拒）
        if !rest.chars().next().is_some_and(crate::js::is_js_space) {
            continue;
        }
        let title = crate::js::trim_js(rest);
        if title.is_empty() {
            continue;
        }
        return truncate_utf16(title, MAX_TITLE_UNITS).to_owned();
    }
    name.to_owned()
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

/// 列出项目规则；只收常规 `.md` 文件，符号链接一律跳过。
///
/// 目录本身可能是工作区外的 junction：先过 realpath 边界，解析不了就返回空列表
/// （Node 端 `.catch(() => null)` 之后 `return []`）。
pub fn list_rules(workspace: &Path) -> Vec<RuleSummary> {
    let Ok(dir) = resolve_within_workspace(workspace, &rules_dir_relative()) else {
        return Vec::new();
    };
    let Ok(entries) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut rules: Vec<RuleSummary> = Vec::new();
    for entry in entries.filter_map(Result::ok) {
        // DirEntry::file_type 不跟随符号链接，与 Dirent.isFile() 同义
        if !entry
            .file_type()
            .map(|kind| kind.is_file())
            .unwrap_or(false)
        {
            continue;
        }
        let file_name = entry.file_name().to_string_lossy().into_owned();
        if !crate::js::to_lower_js(&file_name).ends_with(".md") {
            continue;
        }
        let name = &file_name[..file_name.len() - 3];
        if !is_valid_rule_name(name) {
            continue;
        }
        let Ok(info) = fs::metadata(entry.path()) else {
            continue;
        };
        if !info.is_file() {
            continue;
        }
        // 读不出来（编码不是 UTF-8 等）时 Node 端 `.catch(() => "")`，标题退回文件名
        let content = fs::read_to_string(entry.path()).unwrap_or_default();
        rules.push(RuleSummary {
            name: name.to_owned(),
            title: rule_title(name, &content),
            size: u32::try_from(info.len()).unwrap_or(u32::MAX),
            mtime: crate::js::mtime_date_ms(&info).and_then(crate::history::iso_string),
        });
    }
    // 合法规则名只含 `[a-z0-9-]`：字节序与 ICU 根排序在这个字母表上一致，
    // 所以 `localeCompare` 不构成差异。
    rules.sort_by(|a, b| a.name.cmp(&b.name));
    rules
}

/// 读单条规则。名字非法、文件不存在、不是常规文件、读不出 UTF-8 时返回 `None`。
///
/// 工作区边界解析失败（junction 逃逸）时返回 `Err`——Node 端 `ruleFilePath` 抛错，
/// 由路由链最外层的 catch-all 回 400 `invalid_request`。
pub fn read_rule(workspace: &Path, name: &str) -> Result<Option<RuleRecord>, String> {
    if !is_valid_rule_name(name) {
        return Ok(None);
    }
    let file = resolve_within_workspace(workspace, &rule_file_relative(name))?;
    let Ok(info) = fs::metadata(&file) else {
        return Ok(None);
    };
    if !info.is_file() {
        return Ok(None);
    }
    let Ok(content) = fs::read_to_string(&file) else {
        return Ok(None);
    };
    Ok(Some(RuleRecord {
        name: name.to_owned(),
        content,
        mtime: crate::js::mtime_date_ms(&info).and_then(crate::history::iso_string),
    }))
}

/// `writeRule`：原子写 `<workspace>/.meowcode/rules/<name>.md`。
///
/// 与 Node 端同序：名字校验 → 字节上限 → 工作区边界 → 建目录 → 原子写。
/// 内容没有结尾换行时补一个（`content.endsWith("\n") ? content : content + "\n"`）。
///
/// 工作区边界解析失败（`.meowcode/rules` 是指向外部的 junction）返回 `Err`——Node 端
/// `ruleFilePath` 抛错，由路由链最外层的 catch-all 回 400 `invalid_request`。
pub fn write_rule(workspace: &Path, name: &str, content: &str) -> Result<(), String> {
    if !is_valid_rule_name(name) {
        return Err(INVALID_RULE_NAME_MESSAGE.to_owned());
    }
    // `Buffer.byteLength(content, "utf8")`：Rust 的 str 就是 UTF-8，`len()` 即字节数
    if content.len() > MAX_RULE_BYTES {
        return Err(format!(
            "Rule content is limited to {} KB.",
            MAX_RULE_BYTES / 1024
        ));
    }
    let file = resolve_within_workspace(workspace, &rule_file_relative(name))?;
    if let Some(directory) = file.parent() {
        fs::create_dir_all(directory).map_err(|error| io_message(directory, &error))?;
    }
    let text = if content.ends_with('\n') {
        content.to_owned()
    } else {
        format!("{content}\n")
    };
    write_text_atomic(&file, &text).map_err(|error| io_message(&file, &error))
}

/// `deleteRule`：删掉规则文件。文件不存在（ENOENT）返回 `Ok(false)`，路由据此回 404。
///
/// 名字非法时 Node 直接 `return false`（不碰磁盘、不解析边界）；边界解析失败仍然抛错。
pub fn delete_rule(workspace: &Path, name: &str) -> Result<bool, String> {
    if !is_valid_rule_name(name) {
        return Ok(false);
    }
    let file = resolve_within_workspace(workspace, &rule_file_relative(name))?;
    match fs::remove_file(&file) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        // 目录 / 被占用等：Node 端 `fs.unlink` 同样抛出，走 catch-all 回 400
        Err(error) => Err(io_message(&file, &error)),
    }
}

/// IO 失败给路由链的文本。Node 端是 `error.message`（`EPERM: operation not permitted, open '…'`），
/// Rust 这边拿不到同形的 errno 前缀，只给路径与原因——磁盘契约不覆盖 IO 失败分支。
fn io_message(path: &Path, error: &std::io::Error) -> String {
    format!("{}: {error}", path.display())
}

/// 与 `writeTextAtomic` 同策略：同目录 tmp + fsync + rename。
/// Windows 上杀毒/索引器会短暂锁住目标，rename 失败时退避重试。
/// 目录 fsync 故意不做：Windows 上会失败，也不通用。
fn write_text_atomic(file_path: &Path, text: &str) -> std::io::Result<()> {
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
    use crate::js::utf16_len;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("meow-rules-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join(".meowcode").join("rules")).unwrap();
        fs::canonicalize(&dir).unwrap()
    }

    fn write_rule_file(dir: &Path, name: &str, content: &str) {
        fs::write(
            dir.join(".meowcode")
                .join("rules")
                .join(format!("{name}.md")),
            content,
        )
        .unwrap();
    }

    #[test]
    fn rule_names_are_lowercase_kebab_case() {
        assert!(is_valid_rule_name("a"));
        assert!(is_valid_rule_name("my-rule"));
        assert!(is_valid_rule_name(&"a".repeat(64)));
        assert!(!is_valid_rule_name(&"a".repeat(65)));
        assert!(!is_valid_rule_name(""));
        assert!(!is_valid_rule_name("-lead"));
        assert!(!is_valid_rule_name("trail-"));
        assert!(!is_valid_rule_name("Upper"));
        assert!(!is_valid_rule_name("with_underscore"));
        // 规则目录没有索引文件，不需要像记忆那样拒绝 memory
        assert!(is_valid_rule_name("memory"));
    }

    #[test]
    fn title_is_the_first_markdown_heading_or_the_file_name() {
        assert_eq!(rule_title("n", "# 标题\n正文"), "标题");
        assert_eq!(rule_title("n", "正文\n## 次级\n# 一级"), "次级");
        assert_eq!(rule_title("n", "###### 六级"), "六级");
        // 七个井号不是标题；井号后没有空白也不是
        assert_eq!(rule_title("n", "####### 七级"), "n");
        assert_eq!(rule_title("n", "#紧凑"), "n");
        // 没有标题：退回文件名
        assert_eq!(rule_title("n", "只有正文"), "n");
        assert_eq!(rule_title("n", ""), "n");
        // 标题内部空白原样保留
        assert_eq!(rule_title("n", "## A  B"), "A  B");
        // CRLF 行尾不影响
        assert_eq!(rule_title("n", "# 标题\r\n正文"), "标题");
    }

    #[test]
    fn title_is_capped_at_120_utf16_units() {
        let long = "# ".to_owned() + &"x".repeat(300);
        assert_eq!(utf16_len(&rule_title("n", &long)), 120);
    }

    #[test]
    fn listing_skips_non_md_invalid_names_and_subdirectories() {
        let dir = temp_dir("list");
        write_rule_file(&dir, "beta", "# Beta");
        write_rule_file(&dir, "alpha", "# Alpha");
        write_rule_file(&dir, "Bad Name", "# 跳过");
        write_rule_file(&dir, "notes.txt", "跳过");
        fs::create_dir_all(dir.join(".meowcode").join("rules").join("sub.md")).unwrap();

        let rules = list_rules(&dir);
        // 按名字排序；非法名字、非 .md、子目录都不进列表
        assert_eq!(
            rules
                .iter()
                .map(|rule| rule.name.as_str())
                .collect::<Vec<_>>(),
            ["alpha", "beta"]
        );
        assert_eq!(rules[0].title, "Alpha");
        assert_eq!(rules[0].size, 7);
        assert!(rules[0].mtime.is_some());
    }

    #[test]
    fn a_missing_rules_directory_lists_nothing() {
        let dir = temp_dir("missing");
        fs::remove_dir_all(dir.join(".meowcode").join("rules")).unwrap();
        assert!(list_rules(&dir).is_empty());
    }

    #[test]
    fn reading_returns_content_and_rejects_bad_names_or_missing_files() {
        let dir = temp_dir("read");
        write_rule_file(&dir, "note", "# 标题\n正文\n");
        let record = read_rule(&dir, "note").unwrap().unwrap();
        assert_eq!(record.name, "note");
        assert_eq!(record.content, "# 标题\n正文\n");
        assert!(record.mtime.is_some());

        assert!(read_rule(&dir, "missing").unwrap().is_none());
        // 名字非法：不碰磁盘，也不报错
        assert!(read_rule(&dir, "Bad Name").unwrap().is_none());
    }

    #[test]
    fn reading_through_a_junction_outside_the_workspace_is_an_error() {
        let workspace = temp_dir("escape");
        let outside = temp_dir("escape-outside");
        write_rule_file(&outside, "leaked", "x");
        // 把 .meowcode/rules 换成指向工作区外的 junction
        fs::remove_dir_all(workspace.join(".meowcode").join("rules")).unwrap();
        let link = workspace.join(".meowcode").join("rules");
        let linked = {
            #[cfg(windows)]
            {
                std::process::Command::new("cmd.exe")
                    .args(["/d", "/s", "/c", "mklink", "/J"])
                    .arg(&link)
                    .arg(outside.join(".meowcode").join("rules"))
                    .output()
                    .map(|output| output.status.success())
                    .unwrap_or(false)
            }
            #[cfg(not(windows))]
            {
                std::os::unix::fs::symlink(outside.join(".meowcode").join("rules"), &link).is_ok()
            }
        };
        assert!(linked, "本机应当能创建目录链接");

        // 列表遇到边界失败返回空；单条读取把错误抛给路由（→ 400 invalid_request）
        assert!(list_rules(&workspace).is_empty());
        assert!(read_rule(&workspace, "leaked").is_err());
    }

    #[test]
    fn writing_appends_a_trailing_newline_and_creates_the_directory() {
        let dir = temp_dir("write");
        fs::remove_dir_all(dir.join(".meowcode")).unwrap();

        write_rule(&dir, "note", "# 标题").unwrap();
        let file = dir.join(".meowcode").join("rules").join("note.md");
        assert_eq!(fs::read_to_string(&file).unwrap(), "# 标题\n");

        // 已经有结尾换行时原样写，不再补
        write_rule(&dir, "note", "# 标题\n").unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "# 标题\n");

        // 覆盖已有文件：原子 rename 之后目录里不留临时文件
        write_rule(&dir, "note", "新内容\n").unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "新内容\n");
        let names: Vec<String> = fs::read_dir(dir.join(".meowcode").join("rules"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["note.md"]);
    }

    #[test]
    fn writing_rejects_bad_names_and_oversized_content_without_touching_disk() {
        let dir = temp_dir("write-reject");
        assert_eq!(
            write_rule(&dir, "Bad Name", "x"),
            Err(INVALID_RULE_NAME_MESSAGE.to_owned())
        );
        let oversized = "x".repeat(MAX_RULE_BYTES + 1);
        assert_eq!(
            write_rule(&dir, "big", &oversized),
            Err("Rule content is limited to 64 KB.".to_owned())
        );
        // 正好卡在上限：允许写（Node 是 `>` 而不是 `>=`）
        write_rule(&dir, "exact", &"x".repeat(MAX_RULE_BYTES)).unwrap();
        assert_eq!(list_rules(&dir).len(), 1);
    }

    #[test]
    fn deleting_reports_whether_a_file_was_removed() {
        let dir = temp_dir("delete");
        write_rule_file(&dir, "note", "# 标题\n");
        assert_eq!(delete_rule(&dir, "note"), Ok(true));
        assert!(!dir.join(".meowcode").join("rules").join("note.md").exists());

        // 再删一次：ENOENT → false（路由回 404），不报错
        assert_eq!(delete_rule(&dir, "note"), Ok(false));
        // 名字非法：Node 直接 return false，连边界都不解析
        assert_eq!(delete_rule(&dir, "Bad Name"), Ok(false));
    }

    #[test]
    fn writing_and_deleting_through_a_junction_outside_the_workspace_is_refused() {
        let workspace = temp_dir("write-escape");
        let outside = temp_dir("write-escape-outside");
        // mklink /J 要求链接位置还不存在
        fs::remove_dir_all(workspace.join(".meowcode").join("rules")).unwrap();
        let linked = {
            #[cfg(windows)]
            {
                std::process::Command::new("cmd.exe")
                    .args(["/d", "/s", "/c", "mklink", "/J"])
                    .arg(workspace.join(".meowcode").join("rules"))
                    .arg(outside.join(".meowcode").join("rules"))
                    .output()
                    .map(|output| output.status.success())
                    .unwrap_or(false)
            }
            #[cfg(not(windows))]
            {
                std::os::unix::fs::symlink(
                    outside.join(".meowcode").join("rules"),
                    workspace.join(".meowcode").join("rules"),
                )
                .is_ok()
            }
        };
        assert!(linked, "本机应当能创建目录链接");

        // 写不进去，外部目录里也不会凭空多出文件
        assert!(write_rule(&workspace, "leaked", "x").is_err());
        assert!(
            !outside
                .join(".meowcode")
                .join("rules")
                .join("leaked.md")
                .exists()
        );
        assert!(delete_rule(&workspace, "leaked").is_err());
    }
}
