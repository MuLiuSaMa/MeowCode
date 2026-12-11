//! 导入的写操作：`applyImportItem` / `applyImport`。
//!
//! 对应 `src/server/data-import.ts:1524` / `:1643`，以及 `server.ts:3962` / `:4001`。
//! 写记忆 / 技能 / 任务 / MCP 配置；写完要通知 Node（`reloadAfterMcpChange` /
//! `invalidateInstructions`），由路由层发帧。
//!
//! # 与只读那一刀的分工
//!
//! [`super::plan_import`] 只回 `{ group, name, key? }`——正文是**惰性**的，Node 把它塞进
//! `ImportPlanItem.session.messages()` 闭包，只在 apply 时才解。这里补上的就是那部分：
//! 按 `key` 把来源会话重新定位一遍，再解出 `{ createdAt, messages, cwd }`。
//!
//! 重新定位而不是让 plan 把闭包带出来，是因为 `lib.rs` 的 `ImportPlanItem` 不带 `session`，
//! 而这一刀只能追加、不能改 `plan_import` 的签名。来源数据在 plan 与 apply 之间不会被写
//! （导入只写 `~/.meowcode` 与 `sessionsDir`），所以按 key 重查与 Node 捕获闭包等价；
//! **唯一的例外**是来源在两次调用之间被外部删掉——Node 仍握着闭包里的旧数据，Rust 这边
//! 定位不到就回 `failed`（见 [`SOURCE_MISSING`]）。
//!
//! # 逐字节对齐的几处口径
//!
//! - `JSON.stringify` 一律走 [`meow_store::harness_document::node_json`]：`40.0` / `1e21`
//!   这类数字 serde_json 与 JS 写法不同，会话文件与 `index.json` 都按字节比。
//! - `mcp.json` 的键序走 [`super::js::entries`] 的规则（数组索引键按数值升序在前），
//!   不是 serde_json 的插入序。
//! - 会话文件的文件名用的是**未 resolve 的** cwd 字符串，文件头里的 `cwd` 才是
//!   `path.resolve(cwd)`——两者都按 Node 的口径。
//! - `readCodexRollout` 用的是 `zstdDecompressSync`（**只解第一帧**），与 dsh 的多帧拼接
//!   不是同一个函数。

use std::fs::{self, File};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::Connection;
use rusqlite::types::{Value as SqlValue, ValueRef};
use serde::Serialize;
use serde_json::{Map, Value};

use meow_store::harness_document::node_json;
use meow_store::js::{is_js_space, mtime_ms, resolve_path, trim_js};

use super::sqlite::Cell;
use super::{
    AppId, GroupId, ImportPlanItem, PlanError, basename, basename_without, clip_message, dirname,
    exists, imported_task_keys, js, now_ms, plan_import, qoder_app_db_path, read_dir_names,
    read_meow_mcp, read_text_lossy, sqlite, workbuddy_conversation_files,
    workbuddy_line_to_user_text, zstdframes,
};

// ---------------------------------------------------------------------------
// 常量（照抄 data-import.ts / session-store.ts）
// ---------------------------------------------------------------------------

const MAX_MEMORY_BYTES: u64 = 512 * 1024;
const MAX_IMPORT_MESSAGES: usize = 400;

const MEMORY_INDEX_NAME: &str = "MEMORY.md";

/// 增量索引时从上次索引到的位置向前多读的字节。
const INDEX_BACK_WINDOW_BYTES: u64 = 64 * 1024;
/// 会话头一行远用不到这么多；读不全就当异常文件，走全量解析。
const HEADER_PROBE_BYTES: u64 = 8192;

/// 定位不到来源会话（plan 与 apply 之间被外部删掉）时的失败原因。Node 那边握着闭包，
/// 走不到这一支；这是 Rust 重新定位带来的唯一差异。
pub const SOURCE_MISSING: &str = "source conversation missing";

// ---------------------------------------------------------------------------
// 公开类型
// ---------------------------------------------------------------------------

/// `applyImportItem` 的返回值：`{ status }` 或 `{ status: "failed", reason }`。
#[derive(Debug, Clone, Serialize)]
pub struct ImportItemResult {
    pub status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl ImportItemResult {
    fn imported() -> Self {
        Self {
            status: "imported",
            reason: None,
        }
    }

    fn skipped() -> Self {
        Self {
            status: "skipped",
            reason: None,
        }
    }

    fn failed(reason: impl Into<String>) -> Self {
        Self {
            status: "failed",
            reason: Some(reason.into()),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ImportFailure {
    pub name: String,
    pub reason: String,
}

/// 一个 group 的导入结果。键序照 `ImportGroupReport` 的声明顺序。
#[derive(Debug, Clone, Serialize)]
pub struct ImportGroupReport {
    pub id: &'static str,
    pub imported: Vec<String>,
    pub skipped: Vec<String>,
    pub failed: Vec<ImportFailure>,
}

/// `/import/apply` 的响应。键序照 `ImportReport`：`{ appId, groups, mcpChanged }`。
#[derive(Debug, Clone, Serialize)]
pub struct ImportReport {
    #[serde(rename = "appId")]
    pub app_id: &'static str,
    pub groups: Vec<ImportGroupReport>,
    #[serde(rename = "mcpChanged")]
    pub mcp_changed: bool,
}

// ---------------------------------------------------------------------------
// 入口
// ---------------------------------------------------------------------------

/// 应用 plan 里的一条待导入项。写操作只落在 `~/.meowcode` 与 `sessionsDir`。
///
/// 与 Node 的 `applyImportItem` 多一个 `app_id`：tasks 的正文要按来源重新定位。
/// `Err` 之外的所有分支都被外层的 try/catch 兜成 `{ status: "failed", reason }`。
pub fn apply_import_item(
    home_dir: &Path,
    sessions_dir: &Path,
    cwd: &Path,
    app_id: AppId,
    item: &ImportPlanItem,
) -> ImportItemResult {
    match apply_item(home_dir, sessions_dir, cwd, app_id, item) {
        Ok(result) => result,
        Err(reason) => ImportItemResult::failed(reason),
    }
}

/// 批处理包装：plan + 顺序 apply。`planImport` 抛出去的错误照 Node 原样往外抛
/// （路由层兜成 400 `invalid_request`）。
pub fn apply_import(
    home_dir: &Path,
    sessions_dir: &Path,
    cwd: &Path,
    app_id: AppId,
    groups: &[GroupId],
) -> Result<ImportReport, PlanError> {
    let items = plan_import(home_dir, sessions_dir, app_id, groups)?;
    let mut report = ImportReport {
        app_id: app_id.as_str(),
        groups: Vec::new(),
        mcp_changed: false,
    };
    // `GROUP_IDS.filter((gid) => groups.includes(gid))`：四个 group 的固定顺序
    for id in GroupId::ALL.into_iter().filter(|gid| groups.contains(gid)) {
        let mut group_report = ImportGroupReport {
            id: id.as_str(),
            imported: Vec::new(),
            skipped: Vec::new(),
            failed: Vec::new(),
        };
        for item in items.iter().filter(|entry| entry.group == id.as_str()) {
            let result = apply_import_item(home_dir, sessions_dir, cwd, app_id, item);
            match result.status {
                "imported" => {
                    group_report.imported.push(item.name.clone());
                    if id == GroupId::Mcp {
                        report.mcp_changed = true;
                    }
                }
                "skipped" => group_report.skipped.push(item.name.clone()),
                _ => group_report.failed.push(ImportFailure {
                    name: item.name.clone(),
                    reason: result.reason.unwrap_or_else(|| "unknown".to_owned()),
                }),
            }
        }
        report.groups.push(group_report);
    }
    Ok(report)
}

// ---------------------------------------------------------------------------
// applyImportItem 的四个分支
// ---------------------------------------------------------------------------

fn apply_item(
    home_dir: &Path,
    sessions_dir: &Path,
    cwd: &Path,
    app_id: AppId,
    item: &ImportPlanItem,
) -> Result<ImportItemResult, String> {
    let meow_root = home_dir.join(".meowcode");

    if item.group == GroupId::Mcp.as_str()
        && let Some(entry) = &item.entry
    {
        return apply_mcp(&meow_root, &item.name, entry);
    }

    if item.group == GroupId::Memory.as_str()
        && let (Some(source_path), Some(target_name)) = (&item.source_path, &item.target_name)
    {
        return apply_memory(
            &meow_root,
            source_path,
            target_name,
            item.index_line.as_deref(),
        );
    }

    if item.group == GroupId::Skills.as_str()
        && let Some(source_path) = &item.source_path
    {
        return apply_skill(home_dir, &meow_root, source_path, &item.name);
    }

    if item.group == GroupId::Tasks.as_str()
        && let Some(key) = item.key.as_deref().filter(|key| !key.is_empty())
    {
        return apply_task(home_dir, sessions_dir, cwd, app_id, item, key);
    }

    Ok(ImportItemResult::failed("incomplete plan item"))
}

/// MCP：`mcp.json` 里已有同名条目就跳过，否则整份重写（键序是契约）。
fn apply_mcp(
    meow_root: &Path,
    name: &str,
    entry: &super::McpServerEntry,
) -> Result<ImportItemResult, String> {
    let current = read_meow_mcp(meow_root).map_err(|error| error.message)?;
    if js::truthy(js::get(&current, name)) {
        return Ok(ImportItemResult::skipped());
    }
    let entry_value = serde_json::to_value(entry).map_err(|error| error.to_string())?;
    let servers = with_entry(&current, name, entry_value);
    let mut root = Map::new();
    root.insert("mcpServers".to_owned(), servers);
    write_json_atomic(&meow_root.join("mcp.json"), &Value::Object(root))
        .map_err(|error| io_message(&error))?;
    Ok(ImportItemResult::imported())
}

/// 记忆：源文件必须存在且不超过 512KB，复制过去再往 `MEMORY.md` 追加一行索引。
fn apply_memory(
    meow_root: &Path,
    source_path: &Path,
    target_name: &str,
    index_line: Option<&str>,
) -> Result<ImportItemResult, String> {
    let target = meow_root.join("memory").join(target_name);
    if exists(&target) {
        return Ok(ImportItemResult::skipped());
    }
    let Ok(metadata) = fs::metadata(source_path) else {
        return Ok(ImportItemResult::failed("source file missing"));
    };
    if metadata.len() > MAX_MEMORY_BYTES {
        return Ok(ImportItemResult::failed(format!(
            "larger than {MAX_MEMORY_BYTES} bytes"
        )));
    }
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent).map_err(|error| io_message(&error))?;
    }
    let bytes = fs::read(source_path).map_err(|error| io_message(&error))?;
    let text = String::from_utf8_lossy(&bytes).into_owned();
    write_text_atomic(&target, &text).map_err(|error| io_message(&error))?;
    let line = index_line
        .map(str::to_owned)
        .unwrap_or_else(|| format!("- [{target_name}]({target_name})"));
    append_memory_index(meow_root, &[line])?;
    Ok(ImportItemResult::imported())
}

/// 技能：整目录复制（跳过 `node_modules` / `.git`），再补「我的」标记。
fn apply_skill(
    home_dir: &Path,
    meow_root: &Path,
    source_path: &Path,
    name: &str,
) -> Result<ImportItemResult, String> {
    let target = meow_root.join("skills").join(name);
    // 「我的」只认 manual 标记：导入成功或被跳过（已存在）都要补标记，否则列表里看不到。
    // Node 那边 `.catch(() => undefined)`——标记写失败不影响导入结果。
    let mark = || {
        let _ = write_manual_marker_file(home_dir, name, &format!("skills/{name}"));
    };
    if exists(&target) {
        mark();
        return Ok(ImportItemResult::skipped());
    }
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent).map_err(|error| io_message(&error))?;
    }
    copy_tree(source_path, &target)?;
    mark();
    Ok(ImportItemResult::imported())
}

/// 任务：落盘前再查一次文件头标记（plan 与 apply 之间可能被并发导入过），然后写会话文件。
fn apply_task(
    home_dir: &Path,
    sessions_dir: &Path,
    cwd: &Path,
    app_id: AppId,
    item: &ImportPlanItem,
    key: &str,
) -> Result<ImportItemResult, String> {
    if imported_task_keys(sessions_dir).contains(key) {
        return Ok(ImportItemResult::skipped());
    }
    let source = session_source(home_dir, app_id, key, item)?;
    // 来源会话的 cwd 还存在就用它（会话归属原项目），否则跟随当前工作区
    let session_cwd = match source.cwd.as_deref() {
        Some(source_cwd) if exists(Path::new(source_cwd)) => PathBuf::from(source_cwd),
        _ => cwd.to_path_buf(),
    };
    write_summary_session(
        sessions_dir,
        &session_cwd,
        &item.name,
        &source.messages,
        source.created_at,
        Some(key),
    )?;
    // `flushSessionIndex` 自己吞掉所有错误
    flush_session_index(sessions_dir);
    Ok(ImportItemResult::imported())
}

// ---------------------------------------------------------------------------
// 记忆索引
// ---------------------------------------------------------------------------

/// `appendMemoryIndex`：已有内容不以换行结尾时先补一个换行，再追加。
fn append_memory_index(meow_root: &Path, lines: &[String]) -> Result<(), String> {
    if lines.is_empty() {
        return Ok(());
    }
    let index_path = meow_root.join("memory").join(MEMORY_INDEX_NAME);
    let existing = read_text_lossy(&index_path).unwrap_or_default();
    let separator = if !existing.is_empty() && !existing.ends_with('\n') {
        "\n"
    } else {
        ""
    };
    if let Some(parent) = index_path.parent() {
        fs::create_dir_all(parent).map_err(|error| io_message(&error))?;
    }
    let mut file = fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(&index_path)
        .map_err(|error| io_message(&error))?;
    file.write_all(format!("{separator}{}\n", lines.join("\n")).as_bytes())
        .map_err(|error| io_message(&error))?;
    Ok(())
}

// ---------------------------------------------------------------------------
// 技能目录复制 + manual 标记
// ---------------------------------------------------------------------------

/// `fs.cp(src, dest, { recursive: true, filter })` 的等价物。
///
/// 实测口径（Node 24）：`filter` **对源根目录也会调一次**，根被过滤掉就什么都不建、不报错；
/// 符号链接按链接原样复制（不是解引用成内容）。
fn copy_tree(source: &Path, dest: &Path) -> Result<(), String> {
    if !keep_in_skill_copy(source) {
        return Ok(());
    }
    let metadata = fs::symlink_metadata(source).map_err(|error| io_message(&error))?;
    if metadata.file_type().is_symlink() {
        let target = fs::read_link(source).map_err(|error| io_message(&error))?;
        create_symlink(&target, dest)?;
        return Ok(());
    }
    if metadata.is_dir() {
        fs::create_dir_all(dest).map_err(|error| io_message(&error))?;
        let entries = fs::read_dir(source).map_err(|error| io_message(&error))?;
        for entry in entries.filter_map(Result::ok) {
            copy_tree(&entry.path(), &dest.join(entry.file_name()))?;
        }
        return Ok(());
    }
    fs::copy(source, dest).map_err(|error| io_message(&error))?;
    Ok(())
}

fn keep_in_skill_copy(path: &Path) -> bool {
    let base = basename(path);
    base != "node_modules" && base != ".git"
}

#[cfg(windows)]
fn create_symlink(target: &Path, dest: &Path) -> Result<(), String> {
    let is_dir = fs::metadata(target)
        .map(|meta| meta.is_dir())
        .unwrap_or(false);
    let result = if is_dir {
        std::os::windows::fs::symlink_dir(target, dest)
    } else {
        std::os::windows::fs::symlink_file(target, dest)
    };
    result.map_err(|error| io_message(&error))
}

#[cfg(not(windows))]
fn create_symlink(target: &Path, dest: &Path) -> Result<(), String> {
    std::os::unix::fs::symlink(target, dest).map_err(|error| io_message(&error))
}

/// `writeManualMarkerFile`（`src/server/marketplace.ts:147`）：`~/.meowcode/.marketplace/manual-skill-<id>.json`。
///
/// 失败一律被 `applyImportItem` 的 `.catch(() => undefined)` 吞掉，所以这里只管写对字节。
fn write_manual_marker_file(home_dir: &Path, id: &str, target: &str) -> Result<(), String> {
    if !is_valid_manual_id(id) || id.contains("..") {
        return Err(format!("invalid manual id: {id}"));
    }
    let file = home_dir
        .join(".meowcode")
        .join(".marketplace")
        .join(format!("manual-skill-{id}.json"));
    let mut marker = Map::new();
    marker.insert("id".to_owned(), Value::String(id.to_owned()));
    marker.insert("type".to_owned(), Value::String("skill".to_owned()));
    marker.insert("target".to_owned(), Value::String(target.to_owned()));
    marker.insert("addedAt".to_owned(), Value::String(now_iso()));
    write_json_atomic(&file, &Value::Object(marker)).map_err(|error| io_message(&error))
}

/// `/^[a-z0-9][a-z0-9._-]*$/i`
fn is_valid_manual_id(id: &str) -> bool {
    let mut chars = id.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphanumeric() => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-')
}

// ---------------------------------------------------------------------------
// 会话落盘
// ---------------------------------------------------------------------------

/// `writeSummarySession`：建会话文件（`wx`，撞名挪 1ms 重试）→ 标题 → 逐条消息 → 刷索引。
fn write_summary_session(
    sessions_dir: &Path,
    cwd: &Path,
    title: &str,
    messages: &[ChatMessage],
    created_at: f64,
    source_key: Option<&str>,
) -> Result<(), String> {
    let raw_cwd = cwd.to_string_lossy().into_owned();
    let mut attempt = 0u32;
    loop {
        // `createdAt.getTime() + attempt`：第 k 次重试挪 k 毫秒（首轮不加）
        let stamp = created_at + f64::from(attempt);
        let iso = to_iso(stamp).ok_or_else(|| "Invalid time value".to_owned())?;
        let file_path = sessions_dir.join(session_file_name(&raw_cwd, &iso));
        match create_session_file(&file_path, &raw_cwd, &iso, source_key) {
            Ok(()) => {
                append_session_entries(&file_path, title, messages)?;
                // `store.close()` 里的 `flushSessionIndex`；失败只记日志
                flush_session_index(sessions_dir);
                return Ok(());
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists && attempt < 3 => {
                attempt += 1;
                continue;
            }
            Err(error) => return Err(io_message(&error)),
        }
    }
}

/// `SessionStore.create`：先建目录，再用 `wx` 写一行会话头（撞名绝不覆盖已有会话）。
fn create_session_file(
    file_path: &Path,
    raw_cwd: &str,
    created_at_iso: &str,
    source_key: Option<&str>,
) -> std::io::Result<()> {
    if let Some(parent) = file_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut header = Map::new();
    header.insert("type".to_owned(), Value::String("session".to_owned()));
    header.insert("version".to_owned(), Value::from(2));
    header.insert("id".to_owned(), Value::String(uuid_v4()));
    header.insert(
        "cwd".to_owned(),
        Value::String(resolve_path(raw_cwd).unwrap_or_else(|| raw_cwd.to_owned())),
    );
    header.insert(
        "createdAt".to_owned(),
        Value::String(created_at_iso.to_owned()),
    );
    if let Some(key) = source_key.filter(|key| !key.is_empty()) {
        header.insert("description".to_owned(), Value::String(key.to_owned()));
    }
    let line = format!("{}\n", node_json(&Value::Object(header), None));
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(file_path)?;
    file.write_all(line.as_bytes())?;
    file.sync_data()?;
    Ok(())
}

/// `appendTitle` + 逐条 `appendMessage`：`parentId` 串成一条链，首条的 `parentId` 是 `null`。
///
/// 键序照 Node 的 `build(parentId)`：`type` → `id` → `parentId` → `timestamp` → 载荷字段。
fn append_session_entries(
    file_path: &Path,
    title: &str,
    messages: &[ChatMessage],
) -> Result<(), String> {
    let mut file = fs::OpenOptions::new()
        .append(true)
        .open(file_path)
        .map_err(|error| io_message(&error))?;
    let mut parent_id: Option<String> = None;
    let mut write_entry =
        |entry_type: &str, payload: (&str, Value), parent: &mut Option<String>| {
            let mut line = Map::new();
            line.insert("type".to_owned(), Value::String(entry_type.to_owned()));
            let id = entry_id();
            line.insert("id".to_owned(), Value::String(id.clone()));
            line.insert(
                "parentId".to_owned(),
                match parent.as_deref() {
                    Some(parent) => Value::String(parent.to_owned()),
                    None => Value::Null,
                },
            );
            line.insert("timestamp".to_owned(), Value::String(now_iso()));
            line.insert(payload.0.to_owned(), payload.1);
            let text = format!("{}\n", node_json(&Value::Object(line), None));
            file.write_all(text.as_bytes())
                .map_err(|error| io_message(&error))?;
            *parent = Some(id);
            Ok::<(), String>(())
        };

    write_entry(
        "title",
        ("title", Value::String(title.to_owned())),
        &mut parent_id,
    )?;
    for message in messages {
        write_entry("message", ("message", message.to_value()), &mut parent_id)?;
    }
    file.sync_data().map_err(|error| io_message(&error))?;
    Ok(())
}

/// `sessionFileName(cwd, timestamp)`。
///
/// 注意用的是**未 resolve** 的 cwd 字符串；`stamp` 是 `toISOString()` 把 `:` 与 `.` 换成 `-`。
fn session_file_name(raw_cwd: &str, iso: &str) -> String {
    let safe_cwd = trim_dashes(&collapse_unsafe(&strip_drive_prefix(raw_cwd)));
    let stamp = iso.replace([':', '.'], "-");
    let tail = if safe_cwd.is_empty() {
        "workspace"
    } else {
        &safe_cwd
    };
    format!("{stamp}_{tail}.jsonl")
}

/// `cwd.replace(/^([a-zA-Z]):\\?/, "$1-")`
fn strip_drive_prefix(cwd: &str) -> String {
    let bytes = cwd.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        let rest = if bytes.len() >= 3 && bytes[2] == b'\\' {
            &cwd[3..]
        } else {
            &cwd[2..]
        };
        return format!("{}-{}", &cwd[..1], rest);
    }
    cwd.to_owned()
}

/// `text.replace(/[<>:"/\\|?*\s]+/g, "-")`：连续的危险字符折叠成一个 `-`。
fn collapse_unsafe(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_run = false;
    for c in text.chars() {
        let unsafe_char =
            matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') || is_js_space(c);
        if unsafe_char {
            if !in_run {
                out.push('-');
                in_run = true;
            }
        } else {
            out.push(c);
            in_run = false;
        }
    }
    out
}

/// `text.replace(/^-+|-+$/g, "")`
fn trim_dashes(text: &str) -> String {
    text.trim_start_matches('-')
        .trim_end_matches('-')
        .to_owned()
}

// ---------------------------------------------------------------------------
// 会话索引（flushSessionIndex → listSessions）
// ---------------------------------------------------------------------------

struct IndexedSession {
    summary: Map<String, Value>,
    size: u64,
    mtime_ms: f64,
}

fn flush_session_index(sessions_dir: &Path) {
    let _ = list_sessions(sessions_dir);
}

/// `listSessions`：对账 `index.json`，需要时整份重写。返回值没有用（`flushSessionIndex`
/// 只关心副作用），所以失败一律吞掉。
fn list_sessions(sessions_dir: &Path) -> Result<(), ()> {
    let names: Vec<String> = read_dir_names(sessions_dir)
        .unwrap_or_default()
        .into_iter()
        .filter(|name| name.ends_with(".jsonl"))
        .collect();
    let index_path = sessions_dir.join("index.json");
    let (cached_files, cached_len) = read_session_index(&index_path);

    let mut changed = false;
    let mut files: Vec<(String, Value)> = Vec::new();
    for name in &names {
        let file_path = sessions_dir.join(name);
        let Ok(metadata) = fs::metadata(&file_path) else {
            changed = true;
            continue;
        };
        let size = metadata.len();
        let mtime = mtime_ms(&metadata).unwrap_or(0.0);
        let cached = cached_files.iter().find(|(key, _)| key == name);
        let summary = match cached {
            Some((_, entry))
                if entry.size == size
                    && entry.mtime_ms == mtime
                    && entry.summary.contains_key("id") =>
            {
                Some(summary_from_cache(&entry.summary))
            }
            _ => {
                changed = true;
                parse_session_summary_since(&file_path, size, cached.map(|(_, entry)| entry))
                    .ok()
                    .flatten()
            }
        };
        let Some(summary) = summary else {
            continue;
        };
        let mut indexed = summary;
        indexed.insert("size".to_owned(), Value::from(size));
        indexed.insert("mtimeMs".to_owned(), number_value(mtime));
        files.push((name.clone(), Value::Object(indexed)));
    }

    // Node：`Object.keys(index.files).length !== Object.keys(files).length`，或（没触发长度差时）
    // 任何一个文件名在旧索引里取不到值 → 整份重写。
    let missing_from_cache = files
        .iter()
        .any(|(name, _)| !cached_files.iter().any(|(key, _)| key == name));
    if cached_len != files.len() || missing_from_cache {
        changed = true;
    }
    if changed {
        let mut map = Map::new();
        for (name, value) in files {
            map.insert(name, value);
        }
        let mut root = Map::new();
        root.insert("version".to_owned(), Value::from(1));
        root.insert("files".to_owned(), Value::Object(map));
        let _ = write_json_atomic(&index_path, &Value::Object(root));
    }
    Ok(())
}

/// `readSessionIndex`：坏索引 / 版本不对一律回 `{ version: 1, files: {} }`。
fn read_session_index(index_path: &Path) -> (Vec<(String, IndexedSession)>, usize) {
    let Ok(Some(raw)) = super::read_json_file(index_path) else {
        return (Vec::new(), 0);
    };
    if js::get(&raw, "version") != Some(&Value::from(1)) {
        return (Vec::new(), 0);
    }
    let Some(files) = js::get(&raw, "files") else {
        return (Vec::new(), 0);
    };
    match files {
        Value::Object(map) => {
            let entries = map
                .iter()
                .map(|(key, value)| {
                    (
                        key.clone(),
                        IndexedSession {
                            summary: value.as_object().cloned().unwrap_or_default(),
                            size: value.get("size").and_then(Value::as_u64).unwrap_or(0),
                            mtime_ms: value
                                .get("mtimeMs")
                                .and_then(Value::as_f64)
                                .unwrap_or(f64::NAN),
                        },
                    )
                })
                .collect::<Vec<_>>();
            let len = entries.len();
            (entries, len)
        }
        Value::Array(items) => (Vec::new(), items.len()),
        _ => (Vec::new(), 0),
    }
}

/// 缓存命中：`{ id, cwd, createdAt, updatedAt: cached.updatedAt ?? cached.createdAt, title, messageCount }`。
fn summary_from_cache(cached: &Map<String, Value>) -> Map<String, Value> {
    let mut out = Map::new();
    for key in ["id", "cwd", "createdAt"] {
        if let Some(value) = cached.get(key) {
            out.insert(key.to_owned(), value.clone());
        }
    }
    let updated = cached
        .get("updatedAt")
        .filter(|value| !value.is_null())
        .or_else(|| cached.get("createdAt"));
    if let Some(value) = updated {
        out.insert("updatedAt".to_owned(), value.clone());
    }
    for key in ["title", "messageCount"] {
        if let Some(value) = cached.get(key) {
            out.insert(key.to_owned(), value.clone());
        }
    }
    if let Some(worktree) = cached
        .get("worktree")
        .filter(|value| js::truthy(Some(value)))
    {
        out.insert("worktree".to_owned(), worktree.clone());
    }
    out
}

/// `parseSessionSummary`：整文件读 + 逐行解析。
fn parse_session_summary(file_path: &Path) -> Result<Option<Map<String, Value>>, ()> {
    let text = fs::read(file_path).map_err(|_| ())?;
    let text = String::from_utf8_lossy(&text).into_owned();
    let lines = js::split_lines(&text);
    let header: Value =
        serde_json::from_str(lines.first().copied().unwrap_or("")).map_err(|_| ())?;
    if js::get(&header, "type") != Some(&Value::String("session".to_owned())) {
        return Ok(None);
    }
    let mut summary = Map::new();
    for key in ["id", "cwd", "createdAt"] {
        if let Some(value) = js::get(&header, key) {
            summary.insert(key.to_owned(), value.clone());
        }
    }
    if let Some(created_at) = summary.get("createdAt").cloned() {
        summary.insert("updatedAt".to_owned(), created_at);
    }
    summary.insert("title".to_owned(), Value::Null);
    summary.insert("messageCount".to_owned(), Value::from(0));
    if let Some(worktree) = js::get(&header, "worktree").filter(|value| js::truthy(Some(value))) {
        summary.insert("worktree".to_owned(), worktree.clone());
    }
    apply_summary_lines(&mut summary, &lines[1.min(lines.len())..]);
    Ok(Some(summary))
}

/// `parseSessionSummarySince`：缓存不可用 / 文件变小 / 头对不上 / 窗口里找不到换行 → 全量解析。
fn parse_session_summary_since(
    file_path: &Path,
    size: u64,
    cached: Option<&IndexedSession>,
) -> Result<Option<Map<String, Value>>, ()> {
    let Some(cached) = cached else {
        return parse_session_summary(file_path);
    };
    let message_count = cached.summary.get("messageCount").and_then(Value::as_f64);
    if cached.size == 0 || message_count.is_none() || size < cached.size {
        return parse_session_summary(file_path);
    }
    match incremental_summary(file_path, size, cached) {
        Some(summary) => Ok(Some(summary)),
        None => parse_session_summary(file_path),
    }
}

fn incremental_summary(
    file_path: &Path,
    size: u64,
    cached: &IndexedSession,
) -> Option<Map<String, Value>> {
    let head = read_range(file_path, 0, size.min(HEADER_PROBE_BYTES))?;
    let header_line = head.find('\n')?;
    let header: Value = serde_json::from_str(&head[..header_line]).ok()?;
    if js::get(&header, "type") != Some(&Value::String("session".to_owned()))
        || js::get(&header, "id") != cached.summary.get("id")
    {
        return None;
    }
    let from = cached.size.saturating_sub(INDEX_BACK_WINDOW_BYTES);
    let tail = read_range(file_path, from, size)?;
    let limit = cached.size.checked_sub(from)?.checked_sub(1)? as usize;
    let boundary = last_index_of(&tail, '\n', limit)?;
    let mut summary = Map::new();
    for key in ["id", "cwd", "createdAt"] {
        if let Some(value) = js::get(&header, key) {
            summary.insert(key.to_owned(), value.clone());
        }
    }
    let updated = cached
        .summary
        .get("updatedAt")
        .filter(|value| !value.is_null())
        .or_else(|| cached.summary.get("createdAt"))
        .cloned();
    if let Some(updated) = updated {
        summary.insert("updatedAt".to_owned(), updated);
    }
    if let Some(title) = cached.summary.get("title") {
        summary.insert("title".to_owned(), title.clone());
    }
    if let Some(count) = cached.summary.get("messageCount") {
        summary.insert("messageCount".to_owned(), count.clone());
    }
    if let Some(worktree) = js::get(&header, "worktree").filter(|value| js::truthy(Some(value))) {
        summary.insert("worktree".to_owned(), worktree.clone());
    }
    let rest = &tail[boundary + 1..];
    let lines: Vec<&str> = js::split_lines(rest);
    apply_summary_lines(&mut summary, &lines);
    Some(summary)
}

/// 只看 title / message：其余条目不必 JSON.parse（标记一定原样出现在行里）。
fn apply_summary_lines(summary: &mut Map<String, Value>, lines: &[&str]) {
    for line in lines {
        if line.is_empty()
            || !(line.contains("\"type\":\"title\"") || line.contains("\"type\":\"message\""))
        {
            continue;
        }
        let Ok(entry) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        match js::get(&entry, "type").and_then(Value::as_str) {
            Some("title") => {
                if let Some(title) = js::get(&entry, "title") {
                    summary.insert("title".to_owned(), title.clone());
                }
            }
            Some("message") => {
                let count = summary
                    .get("messageCount")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0);
                summary.insert("messageCount".to_owned(), number_value(count + 1.0));
                if let Some(timestamp) = js::get(&entry, "timestamp") {
                    summary.insert("updatedAt".to_owned(), timestamp.clone());
                }
            }
            _ => {}
        }
    }
}

fn read_range(file_path: &Path, start: u64, end: u64) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = File::open(file_path).ok()?;
    let length = end.saturating_sub(start) as usize;
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut buffer = vec![0u8; length];
    let mut filled = 0usize;
    while filled < length {
        match file.read(&mut buffer[filled..]) {
            Ok(0) => break,
            Ok(count) => filled += count,
            Err(_) => break,
        }
    }
    buffer.truncate(filled);
    Some(String::from_utf8_lossy(&buffer).into_owned())
}

/// `String.prototype.lastIndexOf(needle, fromIndex)`：从 `from_index`（含）往前找。
fn last_index_of(text: &str, needle: char, from_index: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let end = from_index.min(bytes.len().saturating_sub(1));
    (0..=end).rev().find(|index| bytes[*index] == needle as u8)
}

// ---------------------------------------------------------------------------
// 来源会话重新定位 + 正文解析
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct ChatMessage {
    role: String,
    content: String,
}

impl ChatMessage {
    fn new(role: &str, content: String) -> Self {
        Self {
            role: role.to_owned(),
            content,
        }
    }

    fn to_value(&self) -> Value {
        let mut map = Map::new();
        map.insert("role".to_owned(), Value::String(self.role.clone()));
        map.insert("content".to_owned(), Value::String(self.content.clone()));
        Value::Object(map)
    }
}

struct SessionSource {
    created_at: f64,
    messages: Vec<ChatMessage>,
    cwd: Option<String>,
    /// stub 文案里「来源文件」那一行要用的文件名（只有 Codex 与 WorkBuddy 带）。
    source_file: Option<String>,
}

/// 按 `key` 重新定位来源会话。`Err` 是 Node 那边 `toISOString()` 抛的 `Invalid time value`。
fn session_source(
    home_dir: &Path,
    app_id: AppId,
    key: &str,
    item: &ImportPlanItem,
) -> Result<SessionSource, String> {
    let located = match app_id {
        AppId::Codex => codex_source(home_dir, key, item),
        AppId::Qoder | AppId::QoderIntl => qoder_source(home_dir, app_id, key),
        AppId::OpenCode => opencode_source(home_dir, key),
        AppId::Zcode => zcode_source(home_dir, key),
        AppId::Dsh => dsh_source(home_dir, key),
        AppId::WorkBuddy | AppId::WorkBuddyAi => workbuddy_source(home_dir, app_id, key),
    }
    .ok_or_else(|| SOURCE_MISSING.to_owned())?;

    let SessionSource {
        created_at,
        messages,
        cwd,
        source_file,
    } = located;
    if !messages.is_empty() {
        return Ok(SessionSource {
            created_at,
            messages,
            cwd,
            source_file,
        });
    }
    // 正文解不出来 → stub（`item.session.messages()` 的兜底分支）
    let iso = to_iso(created_at).ok_or_else(|| "Invalid time value".to_owned())?;
    Ok(SessionSource {
        created_at,
        messages: vec![ChatMessage::new(
            "user",
            stub_content(app_id, &item.name, &iso, source_file),
        )],
        cwd: None,
        source_file: None,
    })
}

/// stub 文案里的「来源文件」只有 Codex 与 WorkBuddy 带。
fn stub_content(app_id: AppId, title: &str, iso: &str, source_file: Option<String>) -> String {
    let label = match app_id {
        AppId::Codex => "Codex",
        AppId::Qoder => "Qoder CN IDE",
        AppId::QoderIntl => "Qoder",
        AppId::OpenCode => "OpenCode",
        AppId::Zcode => "ZCode",
        AppId::Dsh => "DeepSeek Harness",
        AppId::WorkBuddy => "WorkBuddy",
        AppId::WorkBuddyAi => "WorkBuddyAI",
    };
    let mut text = format!("从 {label} 导入的会话（正文未能解析）。\n\n标题：{title}\n时间：{iso}");
    if let Some(file) = source_file {
        text.push_str(&format!("\n来源文件：{file}"));
    }
    text
}

// ---- Codex ----

fn codex_source(home_dir: &Path, key: &str, item: &ImportPlanItem) -> Option<SessionSource> {
    let file_path = item.source_path.clone()?;
    let id = super::codex_id_from_file_name(&file_path)?;
    if format!("codex:{id}") != key {
        return None;
    }
    let (index, _files) = super::parse_codex_sessions(&home_dir.join(".codex"));
    let meta = index
        .iter()
        .find(|(candidate, _)| *candidate == id)
        .map(|(_, line)| line);
    let created_at = match meta.and_then(|line| line.updated_at.as_ref()) {
        Some(value) if js::truthy(Some(value)) => match value {
            Value::String(text) => js::date_from_iso(text),
            Value::Number(number) => js::date_from_number(number.as_f64().unwrap_or(f64::NAN)),
            Value::Bool(true) => js::date_from_number(1.0),
            _ => f64::NAN,
        },
        _ => match fs::metadata(&file_path)
            .ok()
            .and_then(|meta| mtime_ms(&meta))
        {
            Some(millis) => js::date_from_number(millis),
            None => now_ms(),
        },
    };
    let (messages, cwd) = match read_codex_rollout(&file_path) {
        Ok((messages, cwd)) => (messages, cwd),
        // 解压 / 解析失败 → 交给调用方落 stub
        Err(()) => (Vec::new(), None),
    };
    Some(SessionSource {
        created_at,
        messages,
        cwd,
        source_file: Some(basename(&file_path)),
    })
}

/// `zstdDecompressSync(buf)`：**只解第一帧**，帧后面的数据一律忽略；
/// 空输入 / 坏输入 / 截断的帧都抛。
///
/// 与 `lib.rs::zstdframes::decompress_first_frame` 是同一份实现：那边是 `mod zstdframes`
/// 的私有项（父模块看不到子模块的私有项，`pub(crate) use` 也导不出来），而 Codex rollout
/// 要的正是「只解第一帧」，dsh 的多帧拼接不能拿来顶替，所以这里照抄一份。
fn decompress_first_frame(input: &[u8]) -> Option<Vec<u8>> {
    use zstd::zstd_safe::{DCtx, InBuffer, OutBuffer};
    let mut context = DCtx::try_create()?;
    let mut out = Vec::new();
    let mut input_buffer = InBuffer::around(input);
    let mut chunk = vec![0u8; 64 * 1024];
    loop {
        let mut output_buffer = OutBuffer::around(&mut chunk[..]);
        let expected = context
            .decompress_stream(&mut output_buffer, &mut input_buffer)
            .ok()?;
        let produced = output_buffer.pos();
        out.extend_from_slice(&chunk[..produced]);
        if expected == 0 {
            // 帧结束：和 Node 一样，尾随数据不参与
            return Some(out);
        }
        if produced == 0 && input_buffer.pos() == input.len() {
            // 输入吃完了帧还没结束 → 截断
            return None;
        }
    }
}

/// `readCodexRollout`：只取 user / assistant 的文本消息，包裹上下文与 developer 一律跳过。
fn read_codex_rollout(file_path: &Path) -> Result<(Vec<ChatMessage>, Option<String>), ()> {
    let buffer = fs::read(file_path).map_err(|_| ())?;
    let text = if file_path.to_string_lossy().ends_with(".zst") {
        let decompressed = decompress_first_frame(&buffer).ok_or(())?;
        String::from_utf8_lossy(&decompressed).into_owned()
    } else {
        String::from_utf8_lossy(&buffer).into_owned()
    };
    let mut messages = Vec::new();
    let mut cwd: Option<String> = None;
    for line in js::split_lines(&text) {
        if trim_js(line).is_empty() {
            continue;
        }
        let Ok(entry) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let entry_type = js::get(&entry, "type");
        if entry_type == Some(&Value::String("session_meta".to_owned()))
            && let Some(Value::String(value)) =
                js::get(&entry, "payload").and_then(|payload| js::get(payload, "cwd"))
        {
            cwd = Some(value.clone());
        }
        if entry_type != Some(&Value::String("response_item".to_owned())) {
            continue;
        }
        let Some(payload) = js::get(&entry, "payload") else {
            continue;
        };
        if js::get(payload, "type") != Some(&Value::String("message".to_owned())) {
            continue;
        }
        let role = js::get(payload, "role").and_then(Value::as_str);
        let Some(role @ ("user" | "assistant")) = role else {
            continue;
        };
        let parts = match js::get(payload, "content") {
            Some(Value::Array(parts)) => parts
                .iter()
                .map(|part| match js::get(part, "text") {
                    Some(Value::String(text)) => text.clone(),
                    _ => String::new(),
                })
                .filter(|text| !text.is_empty())
                .collect::<Vec<_>>(),
            _ => Vec::new(),
        };
        let joined = trim_js(&parts.join("\n")).to_owned();
        if joined.is_empty() {
            continue;
        }
        if role == "user" && js::starts_with_tag(&joined) {
            continue;
        }
        messages.push(ChatMessage::new(role, clip_message(&joined)));
        if messages.len() >= MAX_IMPORT_MESSAGES {
            break;
        }
    }
    Ok((messages, cwd))
}

// ---- SQLite 系的会话（Qoder / ZCode / OpenCode） ----

struct DbConversation {
    key: String,
    session_id: Cell,
    cwd: Option<String>,
    created_at: f64,
}

fn qoder_source(home_dir: &Path, app_id: AppId, key: &str) -> Option<SessionSource> {
    let db_path = qoder_app_db_path(home_dir, app_id);
    let conversation = qoder_conversations(&db_path)
        .into_iter()
        .find(|entry| entry.key == key)?;
    let messages = read_qoder_chat_messages(&db_path, &conversation.session_id);
    Some(SessionSource {
        created_at: conversation.created_at,
        messages,
        cwd: conversation.cwd,
        source_file: None,
    })
}

/// `qoderConversationMetas` 的完整版：多带 `sessionId` 与 `cwd`。
/// `rows.map(...)` 语义——任何一行抛 TypeError，整批作废（返回空）。
fn qoder_conversations(db_path: &Path) -> Vec<DbConversation> {
    let Some(connection) = sqlite::open_read_only(db_path) else {
        return Vec::new();
    };
    let Ok(rows) = sqlite::query_all(
        &connection,
        "SELECT session_id, title, cwd, created_at FROM chat_sessions WHERE session_kind = 'standard'",
    ) else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(rows.len());
    for row in rows.iter() {
        let session_id = row.cell("session_id").clone();
        let title_ok = match row.cell("title").opt_trim() {
            Ok(Some(title)) => !title.is_empty() || session_id.slice(0, Some(8)).is_ok(),
            Ok(None) => session_id.slice(0, Some(8)).is_ok(),
            Err(()) => false,
        };
        if !title_ok {
            return Vec::new();
        }
        let created_at = match row.cell("created_at").as_f64() {
            Some(number) => js::date_from_number(number),
            None => now_ms(),
        };
        out.push(DbConversation {
            key: format!("qoder-chat:{}", session_id.to_js_string()),
            cwd: non_empty_text(row.cell("cwd")),
            session_id,
            created_at,
        });
    }
    out
}

/// `readQoderChatMessages`：payload 有两代 schema，以列里的 `role` 为准。
fn read_qoder_chat_messages(db_path: &Path, session_id: &Cell) -> Vec<ChatMessage> {
    let Some(connection) = sqlite::open_read_only(db_path) else {
        return Vec::new();
    };
    let Ok(rows) = query_all_with(
        &connection,
        "SELECT payload_json, role FROM chat_session_messages WHERE session_id = ? ORDER BY sequence",
        &[cell_to_sql(session_id)],
    ) else {
        return Vec::new();
    };
    let mut messages = Vec::new();
    for row in &rows.rows {
        let payload = match parse_cell_json(cell(&rows, row, "payload_json")) {
            Some(payload) => payload,
            None => continue,
        };
        let Some(payload) = payload else {
            // `JSON.parse` 回 null → `p.role` 抛 TypeError → 整条函数回 []
            return Vec::new();
        };
        let payload_role = js::get(&payload, "role").and_then(Value::as_str);
        let role = match payload_role {
            Some(role @ ("user" | "assistant")) => role,
            _ => match cell(&rows, row, "role") {
                Cell::Text(text) => text.as_str(),
                _ => continue,
            },
        };
        if role != "user" && role != "assistant" {
            continue;
        }
        let part_text = match js::get(&payload, "parts") {
            Some(Value::Array(parts)) => {
                let mut collected = Vec::new();
                for part in parts {
                    // `part.type` 在 null 上抛 TypeError → 整条函数回 []
                    if part.is_null() {
                        return Vec::new();
                    }
                    if js::get(part, "type") == Some(&Value::String("text".to_owned()))
                        && let Some(Value::String(text)) = js::get(part, "text")
                    {
                        collected.push(text.clone());
                    }
                }
                trim_js(&collected.join("\n")).to_owned()
            }
            _ => String::new(),
        };
        let text = match js::get(&payload, "text") {
            Some(Value::String(text)) if !trim_js(text).is_empty() => trim_js(text).to_owned(),
            _ => part_text,
        };
        if text.is_empty() {
            continue;
        }
        if role == "user" && js::starts_with_tag(&text) {
            continue;
        }
        messages.push(ChatMessage::new(role, clip_message(&text)));
        if messages.len() >= MAX_IMPORT_MESSAGES {
            break;
        }
    }
    messages
}

fn zcode_source(home_dir: &Path, key: &str) -> Option<SessionSource> {
    let db_path = super::join(home_dir, &[".zcode", "cli", "db", "db.sqlite"]);
    let conversation = zcode_conversations(&db_path)
        .into_iter()
        .find(|entry| entry.key == key)?;
    let messages =
        read_sqlite_part_messages(&db_path, &conversation.session_id, "m.sequence, p.sequence");
    Some(SessionSource {
        created_at: conversation.created_at,
        messages,
        cwd: conversation.cwd,
        source_file: None,
    })
}

fn zcode_conversations(db_path: &Path) -> Vec<DbConversation> {
    let Some(connection) = sqlite::open_read_only(db_path) else {
        return Vec::new();
    };
    let Ok(rows) = sqlite::query_all(
        &connection,
        "SELECT id, title, directory, time_created FROM session \
         WHERE parent_id IS NULL AND time_deleted IS NULL AND task_type = 'interactive'",
    ) else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(rows.len());
    for row in rows.iter() {
        let id = row.cell("id").clone();
        let title_ok = match row.cell("title").opt_trim() {
            Ok(Some(title)) => {
                !title.is_empty()
                    || id
                        .strip_prefix("sess_")
                        .and_then(|rest| Cell::Text(rest).slice(0, Some(8)))
                        .is_ok()
            }
            Ok(None) => id
                .strip_prefix("sess_")
                .and_then(|rest| Cell::Text(rest).slice(0, Some(8)))
                .is_ok(),
            Err(()) => false,
        };
        if !title_ok {
            return Vec::new();
        }
        let created_at = match row.cell("time_created").as_f64() {
            Some(number) => js::date_from_number(number),
            None => now_ms(),
        };
        out.push(DbConversation {
            key: format!("zcode-chat:{}", id.to_js_string()),
            cwd: non_empty_text(row.cell("directory")),
            session_id: id,
            created_at,
        });
    }
    out
}

/// `readSqlitePartMessages`：message/part 三表；最后才 `slice(0, MAX_IMPORT_MESSAGES)`。
fn read_sqlite_part_messages(
    db_path: &Path,
    session_id: &Cell,
    order_by: &str,
) -> Vec<ChatMessage> {
    let Some(connection) = sqlite::open_read_only(db_path) else {
        return Vec::new();
    };
    let sql = format!(
        "SELECT m.id AS mid, m.data AS mdata, p.data AS pdata \
         FROM message m LEFT JOIN part p ON p.message_id = m.id \
         WHERE m.session_id = ? ORDER BY {order_by}"
    );
    let Ok(rows) = query_all_with(&connection, &sql, &[cell_to_sql(session_id)]) else {
        return Vec::new();
    };
    let mut messages: Vec<ChatMessage> = Vec::new();
    let mut current_mid: Option<Cell> = None;
    let mut role: Option<&'static str> = None;
    let mut text_parts: Vec<String> = Vec::new();
    let flush = |messages: &mut Vec<ChatMessage>,
                 role: &mut Option<&'static str>,
                 text_parts: &mut Vec<String>| {
        let text = trim_js(&text_parts.join("\n")).to_owned();
        if let Some(role) = role
            && !text.is_empty()
            && !(*role == "user" && js::starts_with_tag(&text))
        {
            messages.push(ChatMessage::new(role, clip_message(&text)));
        }
        text_parts.clear();
    };
    for row in &rows.rows {
        let mid = cell(&rows, row, "mid");
        if current_mid.as_ref() != Some(mid) {
            flush(&mut messages, &mut role, &mut text_parts);
            current_mid = Some(mid.clone());
            role = None;
            let Some(mdata) = parse_cell_json(cell(&rows, row, "mdata")) else {
                continue;
            };
            let Some(mdata) = mdata else {
                // `mdata.role` 在 null 上抛 TypeError → 整条函数回 []
                return Vec::new();
            };
            role = match js::get(&mdata, "role").and_then(Value::as_str) {
                Some("user") => Some("user"),
                Some("assistant") => Some("assistant"),
                _ => None,
            };
        }
        if role.is_none() || !cell_truthy(cell(&rows, row, "pdata")) {
            continue;
        }
        let Some(Some(part)) = parse_cell_json(cell(&rows, row, "pdata")) else {
            continue;
        };
        if js::get(&part, "type") == Some(&Value::String("text".to_owned()))
            && let Some(Value::String(text)) = js::get(&part, "text")
        {
            text_parts.push(text.clone());
        }
    }
    flush(&mut messages, &mut role, &mut text_parts);
    messages.truncate(MAX_IMPORT_MESSAGES);
    messages
}

struct OpenCodeConversation {
    key: String,
    session_id: Cell,
    db_path: PathBuf,
    schema_v2: bool,
    cwd: Option<String>,
    created_at: f64,
}

fn opencode_source(home_dir: &Path, key: &str) -> Option<SessionSource> {
    let conversation = opencode_conversations(home_dir)
        .into_iter()
        .find(|entry| entry.key == key)?;
    let messages = if conversation.schema_v2 {
        read_opencode_v2_messages(&conversation.db_path, &conversation.session_id)
    } else {
        read_sqlite_part_messages(
            &conversation.db_path,
            &conversation.session_id,
            "m.time_created, m.id, p.time_created, p.id",
        )
    };
    Some(SessionSource {
        created_at: conversation.created_at,
        messages,
        cwd: conversation.cwd,
        source_file: None,
    })
}

/// `opencodeConversationMetas`：桌面端 v2 库优先，旧版 CLI 库兜底。
fn opencode_conversations(home_dir: &Path) -> Vec<OpenCodeConversation> {
    let mut out: Vec<OpenCodeConversation> = Vec::new();
    let data_db_path = super::join(home_dir, &[".local", "share", "opencode", "opencode.db"]);
    if let Some(connection) = sqlite::open_read_only(&data_db_path)
        && let Ok(rows) = sqlite::query_all(
            &connection,
            "SELECT id, title, directory, time_created FROM session_v2 WHERE parent_id IS NULL",
        )
    {
        for row in rows.iter() {
            let id = row.cell("id").clone();
            let title_ok = match row.cell("title").opt_trim() {
                Ok(Some(title)) => !title.is_empty() || id.slice(-8, None).is_ok(),
                Ok(None) => id.slice(-8, None).is_ok(),
                Err(()) => false,
            };
            if !title_ok {
                break;
            }
            out.push(OpenCodeConversation {
                key: format!("opencode-chat:{}", id.to_js_string()),
                cwd: non_empty_text(row.cell("directory")),
                created_at: match row.cell("time_created").as_f64() {
                    Some(number) => js::date_from_number(number),
                    None => now_ms(),
                },
                session_id: id,
                db_path: data_db_path.clone(),
                schema_v2: true,
            });
        }
    }
    if !out.is_empty() {
        return out;
    }
    let config_db_path = super::join(home_dir, &[".config", "opencode", "opencode.db"]);
    let Some(connection) = sqlite::open_read_only(&config_db_path) else {
        return Vec::new();
    };
    let Ok(rows) = sqlite::query_all(
        &connection,
        "SELECT id, title, directory, time_created FROM session WHERE parent_id IS NULL",
    ) else {
        return Vec::new();
    };
    for row in rows.iter() {
        let id = row.cell("id").clone();
        let title_ok = match row.cell("title").opt_trim() {
            Ok(Some(title)) => !title.is_empty() || id.slice(0, Some(8)).is_ok(),
            Ok(None) => id.slice(0, Some(8)).is_ok(),
            Err(()) => false,
        };
        if !title_ok {
            return Vec::new();
        }
        out.push(OpenCodeConversation {
            key: format!("opencode-chat:{}", id.to_js_string()),
            cwd: non_empty_text(row.cell("directory")),
            created_at: match row.cell("time_created").as_f64() {
                Some(number) => js::date_from_number(number),
                None => now_ms(),
            },
            session_id: id,
            db_path: config_db_path.clone(),
            schema_v2: false,
        });
    }
    out
}

/// `readOpencodeV2Messages`：user 是 `{text}`，assistant 是 `{content:[{type:"text"}]}`。
fn read_opencode_v2_messages(db_path: &Path, session_id: &Cell) -> Vec<ChatMessage> {
    let Some(connection) = sqlite::open_read_only(db_path) else {
        return Vec::new();
    };
    let Ok(rows) = query_all_with(
        &connection,
        "SELECT type, data FROM session_message WHERE session_id = ? ORDER BY seq",
        &[cell_to_sql(session_id)],
    ) else {
        return Vec::new();
    };
    let mut messages = Vec::new();
    for row in &rows.rows {
        let row_type = match cell(&rows, row, "type") {
            Cell::Text(text) => text.as_str(),
            _ => continue,
        };
        if row_type != "user" && row_type != "assistant" {
            continue;
        }
        let Some(Some(payload)) = parse_cell_json(cell(&rows, row, "data")) else {
            continue;
        };
        let text = if row_type == "user" {
            match js::get(&payload, "text") {
                Some(Value::String(text)) => text.clone(),
                _ => String::new(),
            }
        } else {
            match js::get(&payload, "content") {
                Some(Value::Array(parts)) => {
                    let mut collected = Vec::new();
                    for part in parts {
                        if part.is_null() {
                            // `part.type` 在 null 上抛 TypeError → 整条函数回 []
                            return Vec::new();
                        }
                        if js::get(part, "type") == Some(&Value::String("text".to_owned()))
                            && let Some(Value::String(text)) = js::get(part, "text")
                        {
                            collected.push(text.clone());
                        }
                    }
                    collected.join("\n")
                }
                _ => String::new(),
            }
        };
        let text = trim_js(&text).to_owned();
        if text.is_empty() {
            continue;
        }
        if row_type == "user" && js::starts_with_tag(&text) {
            continue;
        }
        messages.push(ChatMessage::new(row_type, clip_message(&text)));
        if messages.len() >= MAX_IMPORT_MESSAGES {
            break;
        }
    }
    messages
}

// ---- WorkBuddy ----

struct WorkBuddyDbMeta {
    id: Cell,
    title: String,
    cwd: Option<String>,
    created_at: f64,
}

fn workbuddy_source(home_dir: &Path, app_id: AppId, key: &str) -> Option<SessionSource> {
    let files = workbuddy_conversation_files(home_dir, app_id);
    let file_path = files
        .iter()
        .find(|file| {
            format!(
                "{}-chat:{}",
                app_id.as_str(),
                basename_without(file, ".jsonl")
            ) == key
        })?
        .clone();
    let id = basename_without(&file_path, ".jsonl");

    let connection =
        sqlite::open_read_only(&home_dir.join(app_id.workbuddy_root()).join("workbuddy.db"));
    let mut meta_by_id: Vec<WorkBuddyDbMeta> = Vec::new();
    if let Some(connection) = &connection
        && let Ok(rows) = sqlite::query_all(
            connection,
            "SELECT id, COALESCE(NULLIF(custom_title, ''), title) AS title, cwd, created_at \
             FROM sessions WHERE deleted_at IS NULL",
        )
    {
        for row in rows.iter() {
            let Ok(title) = row.cell("title").opt_trim() else {
                break;
            };
            let meta = WorkBuddyDbMeta {
                id: row.cell("id").clone(),
                title: title.unwrap_or_default(),
                cwd: non_empty_text(row.cell("cwd")),
                created_at: row.cell("created_at").as_f64().unwrap_or(0.0),
            };
            match meta_by_id.iter_mut().find(|entry| entry.id == meta.id) {
                Some(slot) => *slot = meta,
                None => meta_by_id.push(meta),
            }
        }
    }
    let meta = meta_by_id
        .iter()
        .find(|entry| entry.id == Cell::Text(id.clone()));
    // 库可用时只导库里未删除的会话
    if connection.is_some() && meta.is_none() {
        return None;
    }
    let peek = match meta {
        Some(meta) if !meta.title.is_empty() => None,
        _ => super::peek_workbuddy_conversation(&file_path),
    };
    let stat_ms = fs::metadata(&file_path)
        .ok()
        .and_then(|metadata| mtime_ms(&metadata))
        .unwrap_or(0.0);
    let raw = meta
        .map(|meta| meta.created_at)
        .filter(|value| *value != 0.0)
        .or_else(|| {
            peek.as_ref()
                .map(|(_, timestamp)| *timestamp)
                .filter(|value| *value != 0.0)
        })
        .or_else(|| (stat_ms != 0.0).then_some(stat_ms))
        .unwrap_or_else(now_ms);

    let messages = read_workbuddy_messages(&file_path);
    Some(SessionSource {
        created_at: js::date_from_number(raw),
        messages,
        cwd: meta.and_then(|meta| meta.cwd.clone()),
        source_file: Some(basename(&file_path)),
    })
}

/// `readWorkBuddyMessages`：读不到文件当空串；到 400 条就停（**空行也算一次检查**）。
fn read_workbuddy_messages(file_path: &Path) -> Vec<ChatMessage> {
    let text = read_text_lossy(file_path).unwrap_or_default();
    let mut messages = Vec::new();
    for line in js::split_lines(&text) {
        if let Some(content) = workbuddy_line_to_user_text(line) {
            let role = serde_json::from_str::<Value>(line)
                .ok()
                .and_then(|entry| {
                    js::get(&entry, "role")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
                .unwrap_or_default();
            messages.push(ChatMessage::new(&role, content));
        }
        if messages.len() >= MAX_IMPORT_MESSAGES {
            break;
        }
    }
    messages
}

// ---- DeepSeek Harness ----

fn dsh_source(home_dir: &Path, key: &str) -> Option<SessionSource> {
    for file_path in super::dsh_session_files(home_dir) {
        let id = basename(&dirname(&file_path));
        if format!("dsh-chat:{id}") != key {
            continue;
        }
        let parsed = parse_dsh_session_full(&file_path)?;
        return Some(SessionSource {
            created_at: parsed.created_at,
            messages: parsed.messages,
            cwd: parsed.cwd,
            source_file: None,
        });
    }
    None
}

struct DshSession {
    created_at: f64,
    cwd: Option<String>,
    messages: Vec<ChatMessage>,
}

/// `parseDshSession` 的完整版（`lib.rs` 里那份只回标题与时间，正文留给这里）。
fn parse_dsh_session_full(file_path: &Path) -> Option<DshSession> {
    let buffer = fs::read(file_path).ok()?;
    let text = zstdframes::decompress_all_frames(&buffer);
    let mut header: Option<Value> = None;
    let mut entries: Vec<Value> = Vec::new();
    for line in js::split_lines(&text) {
        if trim_js(line).is_empty() {
            continue;
        }
        let Ok(entry) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if !matches!(js::get(&entry, "type"), Some(Value::String(_))) {
            continue;
        }
        if js::get(&entry, "type") == Some(&Value::String("session".to_owned())) && header.is_none()
        {
            header = Some(entry.clone());
        }
        entries.push(entry);
    }
    let header = header?;
    if js::get(&header, "origin") == Some(&Value::String("subagent".to_owned()))
        || js::truthy(js::get(&header, "parentSession"))
        || js::get(&header, "delegationDepth")
            .and_then(Value::as_f64)
            .is_some_and(|depth| depth > 0.0)
    {
        return None;
    }
    let mut messages: Vec<ChatMessage> = Vec::new();
    for entry in &entries {
        let Some(data) = js::get(entry, "data").filter(|value| js::truthy(Some(value))) else {
            continue;
        };
        let entry_type = js::get(entry, "type").and_then(Value::as_str);
        if entry_type == Some("user/message") {
            let source_kind = js::get(data, "source").and_then(|source| js::get(source, "kind"));
            let content = match js::get(data, "content") {
                Some(Value::Array(parts)) => {
                    let mut collected = Vec::new();
                    for part in parts {
                        if part.is_null() {
                            // `part.type` 在 null 上抛 TypeError → 整个会话被丢掉
                            return None;
                        }
                        if js::get(part, "type") == Some(&Value::String("text".to_owned()))
                            && let Some(Value::String(text)) = js::get(part, "text")
                        {
                            collected.push(text.clone());
                        }
                    }
                    collected.join("\n")
                }
                _ => String::new(),
            };
            let text = trim_js(&content).to_owned();
            if text.is_empty() {
                continue;
            }
            if source_kind != Some(&Value::String("user".to_owned())) || js::starts_with_tag(&text)
            {
                continue;
            }
            messages.push(ChatMessage::new("user", clip_message(&text)));
            continue;
        }
        if entry_type == Some("assistant/message") {
            let message = js::get(data, "message");
            let content = match message.and_then(|message| js::get(message, "content")) {
                Some(Value::Array(parts)) => {
                    let mut collected = Vec::new();
                    for part in parts {
                        if part.is_null() {
                            return None;
                        }
                        if js::get(part, "type") == Some(&Value::String("text".to_owned()))
                            && let Some(Value::String(text)) = js::get(part, "text")
                        {
                            collected.push(text.clone());
                        }
                    }
                    collected.join("\n")
                }
                _ => String::new(),
            };
            let text = trim_js(&content).to_owned();
            if !text.is_empty() {
                messages.push(ChatMessage::new("assistant", clip_message(&text)));
            }
            continue;
        }
    }
    messages.truncate(MAX_IMPORT_MESSAGES);
    let created_at = match js::get(&header, "createdAt") {
        Some(Value::Number(number)) => js::date_from_number(number.as_f64().unwrap_or(f64::NAN)),
        _ => now_ms(),
    };
    Some(DshSession {
        created_at,
        cwd: match js::get(&header, "cwd") {
            Some(Value::String(text)) if !text.is_empty() => Some(text.clone()),
            _ => None,
        },
        messages,
    })
}

// ---------------------------------------------------------------------------
// node:sqlite 的参数化查询（`lib.rs` 那份不带参数）
// ---------------------------------------------------------------------------

struct QueryResult {
    names: Vec<String>,
    rows: Vec<Vec<Cell>>,
}

/// `db.prepare(sql).all(...params)`：口径与 `lib.rs::sqlite::query_all` 完全一致
/// （超 ±(2^53-1) 的 INTEGER 让整条 `.all()` 作废、TEXT 用 U+FFFD 补坏字节、BLOB 原样）。
fn query_all_with(
    connection: &Connection,
    sql: &str,
    params: &[SqlValue],
) -> Result<QueryResult, ()> {
    const MAX_SAFE_INTEGER: i64 = 9_007_199_254_740_991;
    let mut statement = connection.prepare(sql).map_err(|_| ())?;
    let names: Vec<String> = statement
        .column_names()
        .iter()
        .map(|name| (*name).to_owned())
        .collect();
    let mut rows = Vec::new();
    let mut cursor = statement
        .query(rusqlite::params_from_iter(params.iter()))
        .map_err(|_| ())?;
    while let Some(row) = cursor.next().map_err(|_| ())? {
        let mut values = Vec::with_capacity(names.len());
        for index in 0..names.len() {
            let value = row.get_ref(index).map_err(|_| ())?;
            values.push(match value {
                ValueRef::Null => Cell::Null,
                ValueRef::Integer(number) => {
                    if !(-MAX_SAFE_INTEGER..=MAX_SAFE_INTEGER).contains(&number) {
                        return Err(());
                    }
                    Cell::Integer(number)
                }
                ValueRef::Real(number) => Cell::Real(number),
                ValueRef::Text(bytes) => Cell::Text(String::from_utf8_lossy(bytes).into_owned()),
                ValueRef::Blob(bytes) => Cell::Blob(bytes.to_vec()),
            });
        }
        rows.push(values);
    }
    Ok(QueryResult { names, rows })
}

fn cell<'a>(result: &'a QueryResult, row: &'a [Cell], name: &str) -> &'a Cell {
    let index = result
        .names
        .iter()
        .position(|candidate| candidate == name)
        .unwrap_or_else(|| panic!("column `{name}` is missing from the SELECT list"));
    &row[index]
}

fn cell_to_sql(cell: &Cell) -> SqlValue {
    match cell {
        Cell::Null => SqlValue::Null,
        Cell::Integer(value) => SqlValue::Integer(*value),
        Cell::Real(value) => SqlValue::Real(*value),
        Cell::Text(text) => SqlValue::Text(text.clone()),
        Cell::Blob(bytes) => SqlValue::Blob(bytes.clone()),
    }
}

/// `!value`：JS 真值判定（对象 / 数组永远真）。
fn cell_truthy(cell: &Cell) -> bool {
    match cell {
        Cell::Null => false,
        Cell::Integer(value) => *value != 0,
        Cell::Real(value) => *value != 0.0 && !value.is_nan(),
        Cell::Text(text) => !text.is_empty(),
        Cell::Blob(_) => true,
    }
}

/// `JSON.parse(cell)`：先把值 `String()` 成文本再解析。`None` = 语法错误（调用方 `continue`），
/// `Some(None)` = 解析出 `null`（调用方要按 TypeError 处理）。
fn parse_cell_json(cell: &Cell) -> Option<Option<Value>> {
    serde_json::from_str::<Value>(&cell.to_js_string())
        .ok()
        .map(Some)
}

fn non_empty_text(cell: &Cell) -> Option<String> {
    match cell {
        Cell::Text(text) if !text.is_empty() => Some(text.clone()),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// mcp.json 的键序
// ---------------------------------------------------------------------------

/// `current[name] = entry` 之后 `JSON.stringify({ mcpServers: current })` 的结果。
fn with_entry(current: &Value, name: &str, entry: Value) -> Value {
    let mut pairs: Vec<(String, Value)> = js::entries(current)
        .into_iter()
        .map(|(key, value)| (key, value.clone()))
        .collect();
    match pairs.iter_mut().find(|(key, _)| key == name) {
        Some(slot) => slot.1 = entry,
        None => pairs.push((name.to_owned(), entry)),
    }
    let mut indexed: Vec<(u32, (String, Value))> = Vec::new();
    let mut named: Vec<(String, Value)> = Vec::new();
    for pair in pairs {
        match js::array_index(&pair.0) {
            Some(index) => indexed.push((index, pair)),
            None => named.push(pair),
        }
    }
    indexed.sort_by_key(|(index, _)| *index);
    let ordered: Vec<(String, Value)> = indexed
        .into_iter()
        .map(|(_, pair)| pair)
        .chain(named)
        .collect();
    if matches!(current, Value::Array(_)) {
        // 数组上挂的非索引属性 `JSON.stringify` 会丢掉；索引键按位置补齐（空洞是 null）
        let mut items: Vec<Value> = Vec::new();
        for (key, value) in ordered {
            let Some(index) = js::array_index(&key) else {
                continue;
            };
            let index = index as usize;
            if items.len() <= index {
                items.resize(index + 1, Value::Null);
            }
            items[index] = value;
        }
        return Value::Array(items);
    }
    let mut map = Map::new();
    for (key, value) in ordered {
        map.insert(key, value);
    }
    Value::Object(map)
}

// ---------------------------------------------------------------------------
// 原子写
// ---------------------------------------------------------------------------

/// `writeTextAtomic`：同目录 tmp + datasync + rename（Windows 上带 EPERM/EACCES/EBUSY 重试）。
fn write_text_atomic(path: &Path, text: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = format!(
        "{}.{}.{}.tmp",
        path.display(),
        std::process::id(),
        random_hex8()
    );
    {
        let mut file = File::create(&tmp)?;
        file.write_all(text.as_bytes())?;
        file.sync_data()?;
    }
    for attempt in 0..6u32 {
        match fs::rename(&tmp, path) {
            Ok(()) => return Ok(()),
            Err(error) if attempt < 5 && is_retryable_rename(&error) => {
                std::thread::sleep(std::time::Duration::from_millis(
                    20 * u64::from(attempt + 1),
                ));
            }
            Err(error) => {
                let _ = fs::remove_file(&tmp);
                return Err(error);
            }
        }
    }
    let _ = fs::remove_file(&tmp);
    Err(std::io::Error::other("rename kept failing"))
}

fn is_retryable_rename(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::PermissionDenied
            | std::io::ErrorKind::ResourceBusy
            | std::io::ErrorKind::Interrupted
    )
}

/// `writeJsonAtomic`（不 pretty）：`JSON.stringify` 的逐字节复刻。
fn write_json_atomic(path: &Path, value: &Value) -> std::io::Result<()> {
    write_text_atomic(path, &node_json(value, None))
}

fn io_message(error: &std::io::Error) -> String {
    error.to_string()
}

// ---------------------------------------------------------------------------
// 时间与随机数
// ---------------------------------------------------------------------------

fn number_value(value: f64) -> Value {
    serde_json::Number::from_f64(value).map_or(Value::Null, Value::Number)
}

/// `new Date().toISOString()`。
fn now_iso() -> String {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or_default();
    to_iso(millis as f64).unwrap_or_else(|| "1970-01-01T00:00:00.000Z".to_owned())
}

/// `new Date(ms).toISOString()`；`NaN` / 越界回 `None`（Node 抛 `RangeError: Invalid time value`）。
fn to_iso(millis: f64) -> Option<String> {
    if !millis.is_finite() || millis.abs() > 8.64e15 {
        return None;
    }
    let millis = millis.trunc() as i64;
    let seconds = millis.div_euclid(1000);
    let sub_millis = millis.rem_euclid(1000);
    let days = seconds.div_euclid(86_400);
    let time_of_day = seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let year_part = if (0..=9999).contains(&year) {
        format!("{year:04}")
    } else if year > 9999 {
        format!("+{year:06}")
    } else {
        format!("-{:06}", -year)
    };
    Some(format!(
        "{year_part}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{sub_millis:03}Z",
        time_of_day / 3600,
        (time_of_day % 3600) / 60,
        time_of_day % 60
    ))
}

/// Howard Hinnant 的 `civil_from_days`：Unix 纪元天数 → 公历年月日。
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let day_of_era = shifted.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = (day_of_year - (153 * month_index + 2) / 5 + 1) as u32;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    } as u32;
    (if month <= 2 { year + 1 } else { year }, month, day)
}

static RANDOM_COUNTER: AtomicU64 = AtomicU64::new(0);

/// SplitMix64：够用的进程内熵（会话 id / entry id / tmp 后缀只要唯一且定长）。
fn random_u64() -> u64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos() as u64)
        .unwrap_or_default();
    let mut state = nanos
        ^ (u64::from(std::process::id()) << 32)
        ^ RANDOM_COUNTER.fetch_add(0x9E37_79B9_7F4A_7C15, AtomicOrdering::Relaxed);
    state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// `randomUUID()`：36 位定长（`index.json` 里的 `size` 依赖这个长度）。
fn uuid_v4() -> String {
    let high = random_u64();
    let low = random_u64();
    let mut bytes = [0u8; 16];
    bytes[..8].copy_from_slice(&high.to_be_bytes());
    bytes[8..].copy_from_slice(&low.to_be_bytes());
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

/// `newEntryId()`：`randomUUID().replace(/-/g, "").slice(0, 16)`。
fn entry_id() -> String {
    format!("{:016x}", random_u64())
}

fn random_hex8() -> String {
    format!("{:08x}", random_u64() as u32)
}

// ---------------------------------------------------------------------------
// 测试
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_file_names_follow_the_node_regexes() {
        assert_eq!(
            session_file_name("D:\\ws\\project", "2026-10-06T03:08:22.591Z"),
            "2026-10-06T03-08-22-591Z_D-ws-project.jsonl"
        );
        assert_eq!(
            session_file_name("D:/ws", "2026-10-06T03:08:22.591Z"),
            "2026-10-06T03-08-22-591Z_D--ws.jsonl"
        );
        assert_eq!(
            session_file_name("D:\\", "2026-10-06T03:08:22.591Z"),
            "2026-10-06T03-08-22-591Z_D.jsonl"
        );
        // 全部被替换成 `-` 之后又全被剥掉 → 兜底成 workspace
        assert_eq!(
            session_file_name("///", "2026-10-06T03:08:22.591Z"),
            "2026-10-06T03-08-22-591Z_workspace.jsonl"
        );
    }

    #[test]
    fn iso_strings_match_date_to_iso_string() {
        assert_eq!(to_iso(0.0).unwrap(), "1970-01-01T00:00:00.000Z");
        assert_eq!(
            to_iso(1_792_245_106_521.0).unwrap(),
            "2026-10-17T13:51:46.521Z"
        );
        assert_eq!(to_iso(-1.0).unwrap(), "1969-12-31T23:59:59.999Z");
        assert!(to_iso(f64::NAN).is_none());
        assert!(to_iso(8.64e15 + 1.0).is_none());
    }

    #[test]
    fn uuid_and_entry_ids_have_the_fixed_node_lengths() {
        let uuid = uuid_v4();
        assert_eq!(uuid.len(), 36);
        assert_eq!(
            uuid.split('-').map(str::len).collect::<Vec<_>>(),
            [8, 4, 4, 4, 12]
        );
        assert_eq!(entry_id().len(), 16);
        assert_ne!(entry_id(), entry_id());
    }

    #[test]
    fn manual_marker_ids_follow_the_marketplace_pattern() {
        assert!(is_valid_manual_id("present-skill"));
        assert!(is_valid_manual_id("A1._-x"));
        assert!(!is_valid_manual_id("-leading"));
        assert!(!is_valid_manual_id(""));
        assert!(!is_valid_manual_id("有中文"));
    }

    #[test]
    fn mcp_objects_keep_the_javascript_key_order() {
        let current = serde_json::json!({ "b": 1, "10": 2, "2": 3, "a": 4 });
        let merged = with_entry(&current, "z", serde_json::json!({ "url": "u" }));
        let text = node_json(&merged, None);
        assert_eq!(text, r#"{"2":3,"10":2,"b":1,"a":4,"z":{"url":"u"}}"#);
    }

    #[test]
    fn clip_message_cuts_at_utf16_code_units() {
        assert_eq!(clip_message("abc"), "abc");
        let long = "x".repeat(crate::MAX_MESSAGE_CHARS + 1);
        let clipped = clip_message(&long);
        assert!(clipped.ends_with("\n…（已截断）"));
        assert_eq!(js::utf16_len(&clipped), crate::MAX_MESSAGE_CHARS + 7);
    }
}
