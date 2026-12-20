//! 会话管理写路由：`POST /sessions/delete` 与 `POST /sessions/branch`
//! （↔ `src/server/server.ts:2122-2216` / `:2217-2342`）。
//!
//! 两条路由在 Node 里都作用在内存 runtime 上，Rust 侧没有 runtime，因此「当前会话」按仓库
//! 统一口径取 `state.json` 的 `lastSessionFile`（与 `/sessions/title`、`/session/switch` 相同）。
//! 逐条对齐的语义：
//!
//! - **`/sessions/delete`**：只接受 sessions 目录顶层的 `.jsonl`（`resolveSessionFile`）；
//!   文件不存在（ENOENT）当成功；其它 unlink 失败回 500 `delete_failed`（libuv 文案）；
//!   删完按 Node 的顺序清理 `subagents/<id>/`（仅当 id 是 UUID）、`.search/<文件名>.json`、
//!   `assets/<id>/`、`.partial/<id>.json`；被删的是当前会话时，立刻在同一 cwd 建一个新会话并把
//!   `state.json` 指过去，响应多一个 `activeSessionId`。否则响应只有 `{ deleted: true }`。
//! - **`/sessions/branch`**：读源会话 → 新头（`parentSessionId` / `rootSessionId` / `worktree`）→
//!   把源 `assets/<sourceId>/` 递归拷到 `assets/<branchId>/` → 逐条复制 `entries[1..]`（跳过
//!   `subagent` 条目；拷贝成功时把 `imageRefs[].file` 的前缀改成分支 id）→ 源会话有标题时补一条
//!   `title`（`"<源标题>（分支）"`，UTF-16 截 100）→ `wx` 写文件（EEXIST 换 8 位后缀重试 4 次）
//!   → 激活（`state.json`）→ 返回 `{ id, cwd, filePath, createdAt, title }`。
//!
//! # 与 Node 的差异（照实记录）
//!
//! 1. **409 `session_busy` 只能看到排队队列**。Node 的 `hasPendingWork` 还包含正在跑的回合 /
//!    压缩 / 后台任务 / 活跃子 Agent / 待审批，这些状态都在 Node 的 runtime 里；Rust 进程里
//!    一条会话只有在本进程投递过 prompt 才有 actor，队列里有条目时 Node 一定也算忙，所以这个
//!    分支只会命中 Node 同样会 409 的情况，不会误报。其余几种忙态在 Rust 侧看不到。
//! 2. **不写 `index.json` / `.search` 影子索引**：索引写者只有 `meow-store` 一处（见
//!    `meow-session` crate 文档）。删除时会删掉 `/.search/<文件名>.json`，与 Node 的
//!    `invalidateSearchIndex` 一致；`index.json` 由下一次 `listSessions` 按磁盘重建。
//! 3. **base64 内联由本模块补上**：Node 的 `SessionStore.load` 会 `hydrateImages()`，所以分支
//!    复制的是「`message.images` / `message.documents` 已带 base64 + 原始 `imageRefs`」的内存态
//!    （`meow-session` 刻意没搬 hydrate）。写分支文件前由 [`hydrate_message_assets`] 复刻这一步，
//!    落盘字节与 Node 一致；读侧投影不变。
//! 4. **删除失败后的 runtime 恢复分支**：Node 会重新 `switchSession(filePath)` 让 runtime 可用；
//!    Rust 的 `state.json` 本来就还指着这个文件，没有需要恢复的内存态。
//! 5. **运行时副作用**：Node 分支时 `switchSession` 会跑 `recoverSession`（收尾上次进程留下的
//!    半截回合）与 `session_start` 插件 hook。Rust 复刻前者（`meow_core::resume::recover_session`，
//!    会往分支文件追加恢复条目）；插件 hook 不跑（Rust 侧没有插件系统）。
//! 6. **「当前会话」的判定**：Node 用内存 `runtime.current`（`target === runtime`），Rust 用
//!    `state.json` 的 `lastSessionFile`。正常路径两者一致；仅当 state.json 指着一条 Node 启动时
//!    没能恢复的会话（`runtime.current` 为空）时，Node 删除后不会补建新会话，Rust 会。
//!
//! 这两条路由都**不发**广播帧：Node 的实现里没有 `broadcast(...)`（对比 `/sessions/title` 的
//! `session_title`），前端靠响应体与下一次 `/sessions` 拉取更新。

use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::post;

use meow_protocol::ErrorBody;
use meow_session::json::{JsObject, JsString, JsValue};
use meow_session::{
    Clock, CreateOptions, IdSource, RandomIds, SessionError, SessionStore, SystemClock,
};

use crate::{AppState, json_response, json_text};

/// `filePath must be a session file.` 的固定文案（删除在 `server.ts:2126`、分支在 `:2221`）。
const SESSION_FILE_REQUIRED: &str = "filePath must be a session file.";

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/sessions/delete", post(sessions_delete))
        .route("/sessions/branch", post(sessions_branch))
}

fn error(status: StatusCode, code: &str, message: impl Into<String>) -> Response {
    json_response(status, &ErrorBody::new(code, message))
}

fn invalid_request(message: impl Into<String>) -> Response {
    error(StatusCode::BAD_REQUEST, "invalid_request", message)
}

fn ok(value: JsValue) -> Response {
    match value.stringify() {
        Some(text) => json_text(StatusCode::OK, text),
        None => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "failed to serialize",
        ),
    }
}

/// `readJsonBody`：空 body 等于 `{}`。非法 JSON 回 400（Node 的外层 catch 也是 400
/// `invalid_request`，只是 `JSON.parse` 的原文没法跨运行时逐字对齐，沿用仓库里同一句文案）。
fn parse_body(body: &Bytes) -> Result<serde_json::Value, Response> {
    if body.is_empty() {
        return Ok(serde_json::Value::Object(Default::default()));
    }
    let value: serde_json::Value =
        serde_json::from_slice(body).map_err(|_| invalid_request("Invalid JSON body."))?;
    // `body` 是 JSON null 时 Node 读 `body.filePath` 会抛 TypeError，外层 catch 转成 400
    if value.is_null() {
        return Err(invalid_request(
            "Cannot read properties of null (reading 'filePath')",
        ));
    }
    Ok(value)
}

// ---------------------------------------------------------------------------
// 路径 / id 的纯函数
// ---------------------------------------------------------------------------

/// `path.resolve` 的 `.` / `..` 归一化（不跟符号链接），与 `routes_session_write` 同口径。
fn normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(component);
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// `resolveSessionFile`（`server.ts:1059`）：只接受 sessions 目录顶层的 `.jsonl`。
fn resolve_session_file(sessions_dir: &Path, input: Option<&serde_json::Value>) -> Option<PathBuf> {
    let raw = input?.as_str()?.trim();
    if raw.is_empty() {
        return None;
    }
    let resolved = match meow_store::js::resolve_path(raw) {
        Some(resolved) => PathBuf::from(resolved),
        None => PathBuf::from(raw),
    };
    let parent = normalize_path(resolved.parent()?);
    if parent != normalize_path(sessions_dir) {
        return None;
    }
    let name = resolved.file_name()?.to_str()?;
    name.ends_with(".jsonl").then_some(resolved)
}

/// `sessionFileName(cwd, timestamp)`（`session-store.ts:2180`）。
fn session_file_name(cwd: &str, stamp: &str) -> String {
    let stripped = match cwd.as_bytes() {
        [drive, b':', ..] if drive.is_ascii_alphabetic() => {
            let rest = if cwd.as_bytes().get(2) == Some(&b'\\') {
                &cwd[3..]
            } else {
                &cwd[2..]
            };
            format!("{}-{}", &cwd[..1], rest)
        }
        _ => cwd.to_owned(),
    };
    let mut safe = String::new();
    let mut pending_dash = false;
    for character in stripped.chars() {
        let replace = meow_store::js::is_js_space(character)
            || matches!(
                character,
                '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*'
            );
        if replace {
            if !pending_dash {
                safe.push('-');
                pending_dash = true;
            }
        } else {
            safe.push(character);
            pending_dash = false;
        }
    }
    let safe = safe.trim_matches('-');
    format!(
        "{stamp}_{}.jsonl",
        if safe.is_empty() { "workspace" } else { safe }
    )
}

/// `new Date().toISOString().replace(/[:.]/g, "-")`。
fn file_stamp() -> String {
    let mut clock = SystemClock;
    clock.now_iso().replace([':', '.'], "-")
}

/// `randomUUID().slice(0, 8)`（前 8 位一定落在第一段十六进制里，不会有连字符）。
fn uuid_prefix(ids: &mut RandomIds) -> String {
    ids.next_uuid().chars().take(8).collect()
}

/// `SUBAGENT_ID_PATTERN`（`server.ts:579`）：`^[0-9a-f]{8}-...{12}$/i`。
fn is_subagent_id(text: &str) -> bool {
    let bytes = text.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    bytes.iter().enumerate().all(|(index, byte)| match index {
        8 | 13 | 18 | 23 => *byte == b'-',
        _ => byte.is_ascii_hexdigit(),
    })
}

fn same_file(left: &Path, right: &Path) -> bool {
    meow_store::js::same_path(&left.to_string_lossy(), &right.to_string_lossy())
}

/// Node 的 libuv 错误文案：`<CODE>: <reason>, <syscall> '<path>'`。
fn node_io_message(path: &Path, syscall: &str, failure: &io::Error) -> String {
    // Windows 上被别的进程占着的文件：libuv 的 unlink 把 ERROR_ACCESS_DENIED 翻成 EPERM
    // （`io_code` 按 `io::ErrorKind` 会先给出 EACCES）。
    let code = if cfg!(windows)
        && syscall == "unlink"
        && failure.kind() == io::ErrorKind::PermissionDenied
        && failure.raw_os_error() == Some(5)
    {
        "EPERM"
    } else {
        meow_session::error::io_code(failure)
    };
    let reason = match code {
        "ENOENT" => "no such file or directory",
        "EACCES" => "permission denied",
        "EPERM" => "operation not permitted",
        "EEXIST" => "file already exists",
        "EISDIR" => "illegal operation on a directory",
        "ENOTDIR" => "not a directory",
        "EBUSY" => "resource busy or locked",
        "ENOSPC" => "no space left on device",
        "ENOTEMPTY" => "directory not empty",
        _ => return format!("{code}: {failure}"),
    };
    format!("{code}: {reason}, {syscall} '{}'", path.to_string_lossy())
}

/// `SessionError` → Node 的 `error.message`（`error instanceof Error ? error.message : …`）。
fn node_error_message(path: &Path, failure: &SessionError) -> String {
    match failure {
        SessionError::Io { source, .. } => node_io_message(path, "open", source),
        SessionError::InvalidSessionFile(file) => format!("Invalid session file: {file}"),
        SessionError::HeaderMissing => "Session header is missing.".to_owned(),
        SessionError::Closed => "Session store is closed.".to_owned(),
        // Node 的 `TypeError.message` 不带 "TypeError: " 前缀。
        SessionError::TypeError(message) => message.clone(),
    }
}

fn entry_type(entry: &JsValue) -> Option<String> {
    entry
        .get("type")
        .and_then(JsValue::as_string)
        .map(JsString::to_string_lossy)
}

fn header_text(header: &JsValue, key: &str) -> Option<String> {
    header
        .get(key)
        .and_then(JsValue::as_string)
        .map(JsString::to_string_lossy)
}

/// `JSON.stringify(value)` 落盘；顶层 `undefined` 在模板字面量里是 "undefined"。
fn stringify(value: &JsValue) -> String {
    value.stringify().unwrap_or_else(|| "undefined".to_owned())
}

/// `SessionStore.title`（`session-store.ts:1255`）：最后一条 `title` 条目的 `title`。
///
/// 返回 `None` 表示没有 title 条目（Node 的 getter 回 `null`）；`Some(Undefined)` 表示有条目
/// 但缺 `title` 字段（Node 回 `undefined`，响应里整键消失）。
fn session_title(entries: &[JsValue]) -> Option<JsValue> {
    for entry in entries.iter().rev() {
        if entry_type(entry).as_deref() != Some("title") {
            continue;
        }
        return Some(entry.get("title").cloned().unwrap_or(JsValue::Undefined));
    }
    None
}

/// `String(value)`：只覆盖标题拼接会遇到的几种。
fn js_string_text(value: &JsValue) -> String {
    match value {
        JsValue::Undefined => "undefined".to_owned(),
        JsValue::Null => "null".to_owned(),
        JsValue::Bool(flag) => flag.to_string(),
        JsValue::Number(number) => meow_session::json::format_js_number(*number),
        JsValue::String(text) => text.to_string_lossy(),
        JsValue::Array(items) => items
            .iter()
            .map(|item| match item {
                JsValue::Null | JsValue::Undefined => String::new(),
                other => js_string_text(other),
            })
            .collect::<Vec<_>>()
            .join(","),
        JsValue::Object(_) => "[object Object]".to_owned(),
    }
}

/// `` `${sourceTitle}（分支）`.slice(0, 100) ``：按 UTF-16 码元截断（可能劈开代理对，
/// `JsString` 能表示孤立代理项，落盘时写成 `\udxxx`，与 Node 相同）。
fn branch_title(source_title: &JsValue) -> JsString {
    let mut units: Vec<u16> = match source_title {
        JsValue::String(text) => text.units().to_vec(),
        other => js_string_text(other).encode_utf16().collect(),
    };
    units.extend("（分支）".encode_utf16());
    JsString::new(units).slice_to(100)
}

// ---------------------------------------------------------------------------
// 分支内容（纯函数）
// ---------------------------------------------------------------------------

/// 分支头（`server.ts:2242-2257` 的对象字面量，键序即落盘顺序）。
fn branch_header(source_header: &JsValue, branch_id: &str, created_at: &str) -> JsObject {
    let mut header = JsObject::new();
    header.set("type", JsValue::from("session"));
    header.set("version", JsValue::number(2.0));
    header.set("id", JsValue::from(branch_id));
    header.set(
        "cwd",
        source_header
            .get("cwd")
            .cloned()
            .unwrap_or(JsValue::Undefined),
    );
    header.set("createdAt", JsValue::from(created_at));
    let source_id = source_header
        .get("id")
        .cloned()
        .unwrap_or(JsValue::Undefined);
    header.set("parentSessionId", source_id.clone());
    // `sourceHeader.rootSessionId ?? sourceHeader.id`（头一定是 session：load 已经校验过）
    let root = match source_header.get("rootSessionId") {
        Some(value) if !matches!(value, JsValue::Null | JsValue::Undefined) => value.clone(),
        _ => source_id,
    };
    header.set("rootSessionId", root);
    if entry_type(source_header).as_deref() == Some("session") {
        if let Some(worktree) = source_header
            .get("worktree")
            .filter(|value| value.is_truthy())
        {
            header.set("worktree", worktree.clone());
        }
    }
    header
}

/// `entry.imageRefs?.length`：真值判断口径与 JS 一致（字符串也数长度）。
fn image_refs_length(entry: &JsValue) -> usize {
    entry.get("imageRefs").map(JsValue::js_length).unwrap_or(0)
}

/// `refs.map(ref => ({ ...ref, file: `${branchId}/${ref.file.split("/")[1] ?? ""}` }))`。
fn rewrite_image_refs(entry: &JsValue, branch_id: &str) -> Result<JsValue, String> {
    let mut object = entry
        .as_object()
        .cloned()
        .ok_or_else(|| "entry.imageRefs.map is not a function".to_owned())?;
    let Some(references) = object.get("imageRefs").and_then(JsValue::as_array) else {
        return Err("entry.imageRefs.map is not a function".to_owned());
    };
    let mut rewritten = Vec::with_capacity(references.len());
    for reference in references {
        let mut reference = reference
            .as_object()
            .cloned()
            .ok_or_else(|| "Cannot read properties of undefined (reading 'file')".to_owned())?;
        let Some(file) = reference.get("file") else {
            return Err("Cannot read properties of undefined (reading 'split')".to_owned());
        };
        let Some(file) = file.as_string() else {
            return Err("ref.file.split is not a function".to_owned());
        };
        let file = file.to_string_lossy();
        // `split("/")[1] ?? ""`：没有第二段时拼出 `<branchId>/`
        let second = file.split('/').nth(1).unwrap_or("");
        reference.set("file", JsValue::from(format!("{branch_id}/{second}")));
        rewritten.push(JsValue::Object(reference));
    }
    object.set("imageRefs", JsValue::Array(rewritten));
    Ok(JsValue::Object(object))
}

/// 分支文件的完整内容（含结尾换行）。
///
/// `entries[0]` 是源会话头；`entries[1..]` 逐条复制并跳过 `subagent`（子 Agent 转录属于源会话
/// 目录，分支不复制文件）。`refs_rewritten` 只在 assets 拷贝成功时为真：Node 拷失败时「引用
/// 照抄，hydrate 时缺图静默跳过」。
fn branch_content(
    entries: &[JsValue],
    branch_id: &str,
    created_at: &str,
    title_entry_id: &str,
    title_timestamp: &str,
    refs_rewritten: bool,
) -> Result<String, String> {
    let Some(source_header) = entries.first() else {
        return Err("Invalid session file.".to_owned());
    };
    let mut lines: Vec<String> = Vec::with_capacity(entries.len() + 1);
    lines.push(stringify(&JsValue::Object(branch_header(
        source_header,
        branch_id,
        created_at,
    ))));
    for entry in entries.iter().skip(1) {
        let kind = entry_type(entry);
        if kind.as_deref() == Some("subagent") {
            continue;
        }
        if refs_rewritten && kind.as_deref() == Some("message") && image_refs_length(entry) > 0 {
            lines.push(stringify(&rewrite_image_refs(entry, branch_id)?));
        } else {
            lines.push(stringify(entry));
        }
    }
    if let Some(title) = session_title(entries).filter(|value| value.is_truthy()) {
        let mut line = JsObject::new();
        line.set("type", JsValue::from("title"));
        line.set("id", JsValue::from(title_entry_id));
        line.set("parentId", JsValue::Null);
        line.set("timestamp", JsValue::from(title_timestamp));
        line.set("title", JsValue::String(branch_title(&title)));
        lines.push(stringify(&JsValue::Object(line)));
    }
    Ok(format!("{}\n", lines.join("\n")))
}

/// `source.cwd`：缺失 / 非字符串时 Node 会在 `sessionFileName` 的 `.replace` 上抛错。
fn source_cwd_text(header: &JsValue) -> Result<String, String> {
    match header.get("cwd") {
        Some(JsValue::String(text)) => Ok(text.to_string_lossy()),
        Some(JsValue::Null) => Err("Cannot read properties of null (reading 'replace')".to_owned()),
        Some(JsValue::Undefined) | None => {
            Err("Cannot read properties of undefined (reading 'replace')".to_owned())
        }
        Some(_) => Err("cwd.replace is not a function".to_owned()),
    }
}

// ---------------------------------------------------------------------------
// `hydrateImages`（`session-store.ts:642`）：分支复制的是内存态条目
// ---------------------------------------------------------------------------

/// `Buffer.prototype.toString("base64")`：标准字母表 + 补齐。
fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let first = u32::from(chunk[0]);
        let second = u32::from(chunk.get(1).copied().unwrap_or(0));
        let third = u32::from(chunk.get(2).copied().unwrap_or(0));
        let bits = (first << 16) | (second << 8) | third;
        out.push(TABLE[(bits >> 18) as usize & 63] as char);
        out.push(TABLE[(bits >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            TABLE[(bits >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[bits as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

/// `path.basename`：Windows 同时把 `\` 当分隔符（引用里的第二段可能带反斜杠）。
fn asset_basename(file_name: &str) -> &str {
    #[cfg(windows)]
    {
        file_name.rsplit(['/', '\\']).next().unwrap_or(file_name)
    }
    #[cfg(not(windows))]
    {
        file_name.rsplit('/').next().unwrap_or(file_name)
    }
}

/// 读一组落盘引用（`assets/<会话 id>/<basename>`）。
fn read_asset_refs(
    references: Option<&JsValue>,
    assets_dir: &Path,
    session_id: &str,
) -> Result<Vec<JsValue>, String> {
    let Some(references) = references else {
        return Ok(Vec::new());
    };
    let Some(items) = references.as_array() else {
        return Err("ref.file.split is not a function".to_owned());
    };
    let mut loaded = Vec::new();
    for reference in items {
        let Some(reference) = reference.as_object() else {
            return Err("Cannot read properties of undefined (reading 'file')".to_owned());
        };
        let Some(file) = reference.get("file") else {
            return Err("Cannot read properties of undefined (reading 'split')".to_owned());
        };
        let Some(file) = file.as_string() else {
            return Err("ref.file.split is not a function".to_owned());
        };
        let file = file.to_string_lossy();
        let mut parts = file.split('/');
        let directory = parts.next().unwrap_or("");
        let name = parts.next().unwrap_or("");
        // 引用里的 file 只允许 "<sessionId>/<name>" 两段，杜绝路径穿越
        if directory.is_empty() || name.is_empty() || file.contains("..") {
            continue;
        }
        if directory != session_id {
            continue;
        }
        let Ok(bytes) = std::fs::read(assets_dir.join(directory).join(asset_basename(name))) else {
            // 单个资产丢失不影响其余（旧会话 / 被清理的资产静默跳过）
            continue;
        };
        let mut item = JsObject::new();
        item.set("data", JsValue::from(base64_encode(&bytes)));
        item.set(
            "mimeType",
            reference
                .get("mimeType")
                .cloned()
                .unwrap_or(JsValue::Undefined),
        );
        if let Some(name) = reference.get("name").filter(|value| value.is_truthy()) {
            item.set("name", name.clone());
        }
        loaded.push(JsValue::Object(item));
    }
    Ok(loaded)
}

/// `hydrateImages` 的单条：把 `imageRefs` / `documentRefs` 指向的资产读回 `message`。
///
/// 只改内存条目（分支随后把它 `JSON.stringify` 进新文件），不改源文件。
fn hydrate_entry_assets(
    entry: &JsValue,
    assets_dir: &Path,
    session_id: &str,
) -> Result<JsValue, String> {
    if entry_type(entry).as_deref() != Some("message") {
        return Ok(entry.clone());
    }
    let image_refs = image_refs_length(entry);
    let document_refs = entry
        .get("documentRefs")
        .map(JsValue::js_length)
        .unwrap_or(0);
    // 两种引用都没有时 Node 连 `entry.message` 都不碰
    if image_refs == 0 && document_refs == 0 {
        return Ok(entry.clone());
    }
    let mut object = entry
        .as_object()
        .cloned()
        .ok_or_else(|| "Cannot read properties of undefined (reading 'message')".to_owned())?;
    let message = match object.get("message") {
        Some(JsValue::Object(message)) => message.clone(),
        Some(JsValue::Null) => {
            return Err("Cannot read properties of null (reading 'images')".to_owned());
        }
        Some(JsValue::Undefined) | None => {
            return Err("Cannot read properties of undefined (reading 'images')".to_owned());
        }
        // 字符串 / 数字：读属性得到 undefined，不会抛
        Some(_) => JsObject::new(),
    };
    let has_images = message.get("images").map(JsValue::js_length).unwrap_or(0) > 0;
    let has_documents = message
        .get("documents")
        .map(JsValue::js_length)
        .unwrap_or(0)
        > 0;
    let images = if has_images || image_refs == 0 {
        Vec::new()
    } else {
        read_asset_refs(entry.get("imageRefs"), assets_dir, session_id)?
    };
    let documents = if has_documents || document_refs == 0 {
        Vec::new()
    } else {
        read_asset_refs(entry.get("documentRefs"), assets_dir, session_id)?
    };
    if images.is_empty() && documents.is_empty() {
        return Ok(entry.clone());
    }
    let mut message = message;
    if !images.is_empty() {
        message.set("images", JsValue::Array(images));
    }
    if !documents.is_empty() {
        message.set("documents", JsValue::Array(documents));
    }
    object.set("message", JsValue::Object(message));
    Ok(JsValue::Object(object))
}

/// 整个会话的 hydrate（`SessionStore.load` → `hydrateImages` 那一遍）。
fn hydrate_message_assets(
    entries: &[JsValue],
    assets_dir: &Path,
    session_id: &str,
) -> Result<Vec<JsValue>, String> {
    let mut hydrated = Vec::with_capacity(entries.len());
    for entry in entries {
        hydrated.push(hydrate_entry_assets(entry, assets_dir, session_id)?);
    }
    Ok(hydrated)
}

// ---------------------------------------------------------------------------
// assets 目录复制（`fs.cp(..., { recursive: true, errorOnExist: true, force: false })`）
// ---------------------------------------------------------------------------

/// 递归复制；目标已存在即报错（`errorOnExist: true` + `force: false`）。
///
/// 符号链接按链接本身复制（Node 的 `fs.cp` 默认 `dereference: false`）。
fn copy_tree(source: &Path, destination: &Path) -> io::Result<()> {
    let metadata = std::fs::symlink_metadata(source)?;
    if metadata.file_type().is_symlink() {
        return copy_symlink(source, destination);
    }
    if let Some(parent) = destination.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if metadata.is_dir() {
        // `create_dir` 在目标存在时报 AlreadyExists，对应 Node 的 errorOnExist
        std::fs::create_dir(destination)?;
        for entry in std::fs::read_dir(source)? {
            let entry = entry?;
            copy_tree(&entry.path(), &destination.join(entry.file_name()))?;
        }
        return Ok(());
    }
    let mut input = std::fs::File::open(source)?;
    let mut output = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(destination)?;
    io::copy(&mut input, &mut output)?;
    Ok(())
}

#[cfg(unix)]
fn copy_symlink(source: &Path, destination: &Path) -> io::Result<()> {
    if let Some(parent) = destination.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::os::unix::fs::symlink(std::fs::read_link(source)?, destination)
}

#[cfg(windows)]
fn copy_symlink(source: &Path, destination: &Path) -> io::Result<()> {
    if let Some(parent) = destination.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let target = std::fs::read_link(source)?;
    // 链接目标是目录还是文件由解析后的实体决定（与 Node 的 junction / symlink 复制一致）
    if std::fs::metadata(source)?.is_dir() {
        std::os::windows::fs::symlink_dir(target, destination)
    } else {
        std::os::windows::fs::symlink_file(target, destination)
    }
}

#[cfg(not(any(unix, windows)))]
fn copy_symlink(source: &Path, destination: &Path) -> io::Result<()> {
    // 其它平台没有稳定的 std 符号链接 API：跟随目标复制
    let target = std::fs::metadata(source)?;
    if target.is_dir() {
        std::fs::create_dir_all(destination)?;
        for entry in std::fs::read_dir(source)? {
            let entry = entry?;
            copy_tree(&entry.path(), &destination.join(entry.file_name()))?;
        }
        Ok(())
    } else {
        std::fs::copy(source, destination).map(|_| ())
    }
}

/// 把 `assets/<source_id>/` 拷到 `assets/<branch_id>/`；任何失败都返回 false（不阻断分支）。
fn copy_assets(sessions_dir: &Path, source_id: &str, branch_id: &str) -> bool {
    let source = sessions_dir.join("assets").join(source_id);
    let destination = sessions_dir.join("assets").join(branch_id);
    copy_tree(&source, &destination).is_ok()
}

// ---------------------------------------------------------------------------
// 删除的会话索引清理 / 新会话
// ---------------------------------------------------------------------------

/// `invalidateSearchIndex`（`session-search.ts:168`）：只认顶层 `.jsonl` 派生的安全文件名。
fn remove_search_index(sessions_dir: &Path, file_path: &Path) {
    let Some(name) = file_path.file_name().and_then(|name| name.to_str()) else {
        return;
    };
    if !name.ends_with(".jsonl") || name.contains('/') || name.contains('\\') || name == ".jsonl" {
        return;
    }
    let _ = std::fs::remove_file(sessions_dir.join(".search").join(format!("{name}.json")));
}

/// 在 `cwd` 下建一个只有头部的新会话（`newSession`，`runtime.ts:2484`）。
///
/// 文件名与头部 cwd 都用 `path.resolve(cwd)` 之后的值——与 Node 的 `newSession` 第一步一致；
/// `wx` + 4 次 EEXIST 换后缀重试。失败按 Node 的行为冒泡（删除当前会话时由外层转成 400）。
fn create_fresh_session(sessions_dir: &Path, cwd: &str) -> Result<(String, PathBuf), String> {
    let resolved = meow_store::js::resolve_path(cwd).unwrap_or_else(|| cwd.to_owned());
    let mut file_path = sessions_dir.join(session_file_name(&resolved, &file_stamp()));
    let mut ids = RandomIds::default();
    for attempt in 0..4 {
        match SessionStore::create(&file_path, &resolved, &CreateOptions::default()) {
            Ok(mut store) => {
                let id = store.id().unwrap_or_default();
                let _ = store.close();
                return Ok((id, file_path));
            }
            Err(SessionError::Io { code: "EEXIST", .. }) if attempt < 3 => {
                let suffix = uuid_prefix(&mut ids);
                let name = file_path
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let base = name.strip_suffix(".jsonl").unwrap_or(&name).to_owned();
                file_path = sessions_dir.join(format!("{base}_{suffix}.jsonl"));
            }
            Err(failure) => return Err(node_error_message(&file_path, &failure)),
        }
    }
    Err("Failed to create the session file.".to_owned())
}

/// Node 的 `hasPendingWork` 里 Rust 能看到的那部分：本进程投递过 prompt 且还有回合
/// 在跑 / 队列里有条目（含 error 后暂停的队列），或该会话还有正在运行的子 Agent。
pub(crate) fn session_has_pending_work(file_path: &Path) -> bool {
    if crate::routes_prompt::session_queue(file_path)
        .is_some_and(|queue| queue.in_flight() > 0 || !queue.snapshots().is_empty())
    {
        return true;
    }
    let session_id = SessionStore::load(file_path)
        .ok()
        .and_then(|store| store.id().ok())
        .filter(|id| !id.is_empty());
    session_id.is_some_and(|id| {
        crate::turn_host::has_live_children(&id)
            || crate::turn_host::has_background_jobs(&id)
            || crate::approvals::shared().pending_for_session(&id)
            || crate::ask_broker::shared().pending_for_session(&id)
            || crate::routes_session_compact::is_compacting_session(&id)
    })
}

// ---------------------------------------------------------------------------
// POST /sessions/delete
// ---------------------------------------------------------------------------

pub async fn sessions_delete(State(state): State<AppState>, body: Bytes) -> Response {
    let value = match parse_body(&body) {
        Ok(value) => value,
        Err(response) => return response,
    };
    let sessions_dir = state.inner.catalog.sessions_dir().to_path_buf();
    let Some(file_path) = resolve_session_file(&sessions_dir, value.get("filePath")) else {
        return invalid_request(SESSION_FILE_REQUIRED);
    };
    // Node：findRuntimeForSessionFile + hasPendingWork → 409（Rust 只覆盖排队这一种，见模块文档）
    if session_has_pending_work(&file_path) {
        return error(
            StatusCode::CONFLICT,
            "session_busy",
            "该会话还在生成、排队或等待审批，先停止后再删除。",
        );
    }
    let current = meow_store::history::current_session_file(&sessions_dir);
    let is_current = current
        .as_ref()
        .is_some_and(|path| same_file(path, &file_path));
    // 删除文件前先记下会话 id / cwd：Node 从 runtime 取，Rust 从会话头取（读不到就没有）
    let loaded = SessionStore::load(&file_path).ok();
    let target_cwd = loaded
        .as_ref()
        .and_then(|store| header_text(store.entries().first()?, "cwd"));
    let target_id = loaded
        .as_ref()
        .and_then(|store| store.id().ok())
        .filter(|id| !id.is_empty());

    if let Err(failure) = std::fs::remove_file(&file_path) {
        if failure.kind() != io::ErrorKind::NotFound {
            // Node 在这里会重新 switchSession 让 runtime 可用；Rust 的 state.json 仍指着它
            return error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "delete_failed",
                node_io_message(&file_path, "unlink", &failure),
            );
        }
    }

    if let Some(id) = target_id.as_deref() {
        // `sessions/subagents/<父id>/`：只有 UUID 形状的 id 才有这个目录
        if is_subagent_id(id) {
            let _ = std::fs::remove_dir_all(sessions_dir.join("subagents").join(id));
        }
    }
    remove_search_index(&sessions_dir, &file_path);
    if let Some(id) = target_id.as_deref() {
        let _ = std::fs::remove_dir_all(sessions_dir.join("assets").join(id));
        let _ = std::fs::remove_file(sessions_dir.join(".partial").join(format!("{id}.json")));
    }

    let mut object = JsObject::new();
    object.set("deleted", JsValue::Bool(true));
    if is_current {
        // 当前会话被删掉：立刻在同一个工作区开新会话，前端不用处理空状态
        let cwd =
            target_cwd.unwrap_or_else(|| state.inner.workspace.to_string_lossy().into_owned());
        match create_fresh_session(&sessions_dir, &cwd) {
            Ok((session_id, new_path)) => {
                // Node 的 rememberActiveSession 吞掉写失败（stateWriteChain.catch）
                let _ = meow_store::session_state::SessionStateStore::new(&sessions_dir)
                    .remember_active_session(&new_path);
                crate::node_peer::emit_session_start(&session_id, &cwd);
                object.set("activeSessionId", JsValue::from(session_id));
            }
            Err(message) => return invalid_request(message),
        }
    }
    ok(JsValue::Object(object))
}

// ---------------------------------------------------------------------------
// POST /sessions/branch
// ---------------------------------------------------------------------------

pub async fn sessions_branch(State(state): State<AppState>, body: Bytes) -> Response {
    let value = match parse_body(&body) {
        Ok(value) => value,
        Err(response) => return response,
    };
    let sessions_dir = state.inner.catalog.sessions_dir().to_path_buf();
    let Some(file_path) = resolve_session_file(&sessions_dir, value.get("filePath")) else {
        return invalid_request(SESSION_FILE_REQUIRED);
    };
    if session_has_pending_work(&file_path) {
        return error(
            StatusCode::CONFLICT,
            "session_busy",
            "该会话还在生成、排队或等待审批，停止后再创建分支。",
        );
    }
    match branch_session(&sessions_dir, &file_path) {
        Ok(body) => json_text(StatusCode::OK, body),
        Err(message) => error(StatusCode::INTERNAL_SERVER_ERROR, "branch_failed", message),
    }
}

/// 分支主体：Node 的 `try { … } catch { 500 branch_failed }` 包住的那一整段。
fn branch_session(sessions_dir: &Path, file_path: &Path) -> Result<String, String> {
    let source =
        SessionStore::load(file_path).map_err(|failure| node_error_message(file_path, &failure))?;
    let entries = source.entries().to_vec();
    let Some(source_header) = entries.first().cloned() else {
        return Err(format!(
            "Invalid session file: {}",
            file_path.to_string_lossy()
        ));
    };
    let source_id = header_text(&source_header, "id").unwrap_or_default();
    // Node 的 load 已经把资产读回内存条目；分支复制的是那份内存态（含 base64）
    let entries = hydrate_message_assets(&entries, &sessions_dir.join("assets"), &source_id)?;
    // `sessionFileName(source.cwd, new Date())` 在写文件时才用；先算出来放进错误路径
    let source_cwd = source_cwd_text(&source_header)?;

    let mut ids = RandomIds::default();
    let branch_id = ids.next_uuid();
    let created_at = SystemClock.now_iso();

    // 分支图片资产：源会话没有 assets 目录（ENOENT）属常态，拷贝失败一律降级
    let refs_rewritten = !source_id.is_empty() && copy_assets(sessions_dir, &source_id, &branch_id);

    let title_entry_id = meow_session::new_entry_id();
    let title_timestamp = SystemClock.now_iso();
    let content = branch_content(
        &entries,
        &branch_id,
        &created_at,
        &title_entry_id,
        &title_timestamp,
        refs_rewritten,
    )?;
    let branch_path = write_branch_file(sessions_dir, &source_cwd, &content)?;

    // Node：`next.switchSession(branchPath)` 会加载分支文件并收尾上次进程留下的半截回合
    let mut store = SessionStore::load(&branch_path)
        .map_err(|failure| node_error_message(&branch_path, &failure))?;
    let mut recovery_ids = RandomIds::default();
    if let Err(failure) = meow_core::resume::recover_session(&mut store, &mut recovery_ids) {
        let _ = store.close();
        return Err(node_error_message(&branch_path, &failure));
    }
    let _ = store.flush();
    let response = branch_response(&store, &branch_path);
    let _ = store.close();

    // Node 的 rememberActiveSession 吞掉写失败
    let _ = meow_store::session_state::SessionStateStore::new(sessions_dir)
        .remember_active_session(&branch_path);
    crate::node_peer::emit_session_start(&branch_id, &source_cwd);
    response
}

/// `wx` 写分支文件；EEXIST 时给文件名加 `_<uuid8>` 重试，最多 4 次（`server.ts:2303-2315`）。
fn write_branch_file(
    sessions_dir: &Path,
    source_cwd: &str,
    content: &str,
) -> Result<PathBuf, String> {
    let mut branch_path = sessions_dir.join(session_file_name(source_cwd, &file_stamp()));
    let mut ids = RandomIds::default();
    for attempt in 0..4 {
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&branch_path)
        {
            Ok(mut handle) => {
                if let Err(failure) = handle.write_all(content.as_bytes()) {
                    return Err(node_io_message(&branch_path, "write", &failure));
                }
                return Ok(branch_path);
            }
            Err(failure) if failure.kind() == io::ErrorKind::AlreadyExists && attempt < 3 => {
                let suffix = uuid_prefix(&mut ids);
                let name = branch_path
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let base = name.strip_suffix(".jsonl").unwrap_or(&name).to_owned();
                branch_path = sessions_dir.join(format!("{base}_{suffix}.jsonl"));
            }
            Err(failure) => return Err(node_io_message(&branch_path, "open", &failure)),
        }
    }
    Err("Failed to create the branch file.".to_owned())
}

/// `sendJson(200, { id, cwd, filePath, createdAt, title })`：键序即契约。
fn branch_response(store: &SessionStore, branch_path: &Path) -> Result<String, String> {
    let header = store
        .entries()
        .first()
        .cloned()
        .unwrap_or(JsValue::Undefined);
    let mut object = JsObject::new();
    object.set(
        "id",
        header.get("id").cloned().unwrap_or(JsValue::Undefined),
    );
    object.set(
        "cwd",
        header.get("cwd").cloned().unwrap_or(JsValue::Undefined),
    );
    object.set(
        "filePath",
        JsValue::from(branch_path.to_string_lossy().as_ref()),
    );
    object.set(
        "createdAt",
        header
            .get("createdAt")
            .cloned()
            .unwrap_or(JsValue::Undefined),
    );
    object.set(
        "title",
        session_title(store.entries()).unwrap_or(JsValue::Null),
    );
    JsValue::Object(object)
        .stringify()
        .ok_or_else(|| "failed to serialize".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(text: &str) -> JsValue {
        JsValue::parse(text).expect("fixture is valid JSON")
    }

    #[test]
    fn session_file_name_matches_node() {
        assert_eq!(
            session_file_name("/work/proj", "2026-01-01T00-00-00-000Z"),
            "2026-01-01T00-00-00-000Z_work-proj.jsonl"
        );
        assert_eq!(
            session_file_name("C:\\work\\proj", "stamp"),
            "stamp_C-work-proj.jsonl"
        );
        // safeCwd 为空时回 "workspace"
        assert_eq!(session_file_name("/", "stamp"), "stamp_workspace.jsonl");
        // 连续分隔符折叠成一个 "-"
        assert_eq!(session_file_name("/a//b  c", "s"), "s_a-b-c.jsonl");
    }

    #[test]
    fn subagent_ids_are_uuid_shaped() {
        assert!(is_subagent_id("11111111-1111-4111-8111-111111111111"));
        assert!(is_subagent_id("ABCDEF01-2345-6789-abcd-ef0123456789"));
        assert!(!is_subagent_id("11111111-1111-4111-8111-11111111111"));
        assert!(!is_subagent_id("11111111111141118111111111111111"));
        assert!(!is_subagent_id("sess-a"));
    }

    #[test]
    fn branch_content_layout_and_filters() {
        let entries = vec![
            entry(
                r#"{"type":"session","version":2,"id":"sess-a","cwd":"/work/proj","createdAt":"2026-01-01T00:00:00.000Z","rootSessionId":"root-1","worktree":{"base":"main"}}"#,
            ),
            entry(
                r#"{"type":"message","id":"m1","parentId":null,"timestamp":"t","message":{"role":"user","content":"hi"},"imageRefs":[{"file":"sess-a/img-0.png","mimeType":"image/png","name":"p.png"}]}"#,
            ),
            entry(r#"{"type":"subagent","agentId":"a1","status":"completed"}"#),
            entry(r#"{"type":"queued_prompt","id":"q1","queueId":"q1","text":"next"}"#),
            entry(r#"{"type":"title","id":"t1","parentId":null,"timestamp":"t","title":"Hello"}"#),
        ];
        let content = branch_content(
            &entries,
            "branch-1",
            "2026-02-02T00:00:00.000Z",
            "title-id",
            "2026-02-02T00:00:00.000Z",
            true,
        )
        .expect("branch content");
        let lines: Vec<&str> = content.trim_end_matches('\n').split('\n').collect();
        assert_eq!(
            lines[0],
            r#"{"type":"session","version":2,"id":"branch-1","cwd":"/work/proj","createdAt":"2026-02-02T00:00:00.000Z","parentSessionId":"sess-a","rootSessionId":"root-1","worktree":{"base":"main"}}"#
        );
        assert_eq!(
            lines[1],
            r#"{"type":"message","id":"m1","parentId":null,"timestamp":"t","message":{"role":"user","content":"hi"},"imageRefs":[{"file":"branch-1/img-0.png","mimeType":"image/png","name":"p.png"}]}"#
        );
        // 排队消息照抄（Node 只过滤 subagent）
        assert_eq!(
            lines[2],
            r#"{"type":"queued_prompt","id":"q1","queueId":"q1","text":"next"}"#
        );
        // 源的 title 条目照抄，新 title 追加在最后
        assert_eq!(
            lines[3],
            r#"{"type":"title","id":"t1","parentId":null,"timestamp":"t","title":"Hello"}"#
        );
        assert_eq!(
            lines[4],
            r#"{"type":"title","id":"title-id","parentId":null,"timestamp":"2026-02-02T00:00:00.000Z","title":"Hello（分支）"}"#
        );
        assert_eq!(lines.len(), 5);
    }

    #[test]
    fn branch_content_without_asset_copy_keeps_the_refs() {
        let entries = vec![
            entry(
                r#"{"type":"session","version":2,"id":"sess-a","cwd":"/work/proj","createdAt":"c"}"#,
            ),
            entry(
                r#"{"type":"message","id":"m1","message":{"role":"user","content":"hi"},"imageRefs":[{"file":"sess-a/img-0.png","mimeType":"image/png"}]}"#,
            ),
        ];
        let content = branch_content(&entries, "branch-1", "now", "t", "now", false).unwrap();
        assert!(content.contains(r#""file":"sess-a/img-0.png""#));
        assert!(!content.contains("branch-1/img-0.png"));
    }

    #[test]
    fn title_is_appended_only_when_the_source_has_one() {
        let entries = vec![entry(
            r#"{"type":"session","version":2,"id":"sess-a","cwd":"/w","createdAt":"c"}"#,
        )];
        let content = branch_content(&entries, "branch-1", "now", "t", "now", false).unwrap();
        let lines: Vec<&str> = content.trim_end_matches('\n').split('\n').collect();
        assert_eq!(lines.len(), 1);
    }

    #[test]
    fn branch_title_clips_to_one_hundred_utf16_units() {
        let long = "字".repeat(120);
        let title = branch_title(&JsValue::from(long.as_str()));
        assert_eq!(title.len(), 100);
        assert_eq!(title.to_string_lossy(), "字".repeat(100));
    }

    #[test]
    fn image_ref_uses_only_the_first_two_segments() {
        let entry = entry(
            r#"{"type":"message","imageRefs":[{"file":"sess-a/a/b.png","mimeType":"image/png"}]}"#,
        );
        let rewritten = rewrite_image_refs(&entry, "branch-1").unwrap();
        let refs = rewritten
            .get("imageRefs")
            .and_then(JsValue::as_array)
            .unwrap();
        assert_eq!(
            refs[0]
                .get("file")
                .and_then(JsValue::as_string)
                .map(JsString::to_string_lossy),
            Some("branch-1/a".to_owned())
        );
    }

    #[test]
    fn copy_tree_copies_nested_files_and_refuses_to_overwrite() {
        let root = std::env::temp_dir().join(format!(
            "meow-manage-copy-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| elapsed.as_nanos())
                .unwrap_or(0)
        ));
        let source = root.join("source");
        std::fs::create_dir_all(source.join("nested")).unwrap();
        std::fs::write(source.join("a.png"), b"a").unwrap();
        std::fs::write(source.join("nested/b.png"), b"b").unwrap();
        let destination = root.join("destination");
        copy_tree(&source, &destination).unwrap();
        assert_eq!(std::fs::read(destination.join("a.png")).unwrap(), b"a");
        assert_eq!(
            std::fs::read(destination.join("nested/b.png")).unwrap(),
            b"b"
        );
        // errorOnExist: true / force: false
        assert!(copy_tree(&source, &destination).is_err());
        let _ = std::fs::remove_dir_all(root);
    }

    fn unique_assets_root(tag: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "meow-manage-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| elapsed.as_nanos())
                .unwrap_or(0)
        ))
    }

    #[test]
    fn base64_encoding_matches_node() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"png-a"), "cG5nLWE=");
    }

    #[test]
    fn hydration_inlines_assets_and_keeps_the_refs() {
        let root = unique_assets_root("hydrate");
        let assets = root.join("assets");
        std::fs::create_dir_all(assets.join("sess-a")).unwrap();
        std::fs::write(assets.join("sess-a").join("img-0.png"), b"png-a").unwrap();

        let entry = entry(
            r#"{"type":"message","id":"m1","message":{"role":"user","content":"look"},"imageRefs":[{"file":"sess-a/img-0.png","mimeType":"image/png","name":"p.png"}]}"#,
        );
        let hydrated = hydrate_entry_assets(&entry, &assets, "sess-a").unwrap();

        // message 里多出 images（键序：原有键 → images），引用原样保留
        let expected = JsValue::parse(
            r#"{"type":"message","id":"m1","message":{"role":"user","content":"look","images":[{"data":"cG5nLWE=","mimeType":"image/png","name":"p.png"}]},"imageRefs":[{"file":"sess-a/img-0.png","mimeType":"image/png","name":"p.png"}]}"#,
        )
        .unwrap();
        assert_eq!(hydrated, expected);
        assert_eq!(
            hydrated
                .get("imageRefs")
                .and_then(JsValue::as_array)
                .map(|refs| refs.len()),
            Some(1)
        );
        // 源条目没有被改（clone 语义）
        assert!(entry.get("message").and_then(|m| m.get("images")).is_none());

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn hydration_skips_missing_foreign_and_escaping_refs() {
        let root = unique_assets_root("hydrate-skip");
        let assets = root.join("assets");
        std::fs::create_dir_all(assets.join("other")).unwrap();
        std::fs::write(assets.join("other").join("img.png"), b"x").unwrap();

        let entry = entry(
            r#"{"type":"message","id":"m1","message":{"role":"user","content":"x"},"imageRefs":[{"file":"sess-a/missing.png","mimeType":"image/png"},{"file":"other/img.png","mimeType":"image/png"},{"file":"../evil.png","mimeType":"image/png"}]}"#,
        );
        let hydrated = hydrate_entry_assets(&entry, &assets, "sess-a").unwrap();
        assert!(
            hydrated
                .get("message")
                .and_then(|m| m.get("images"))
                .is_none()
        );

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn hydration_leaves_entries_without_refs_untouched() {
        let entry =
            entry(r#"{"type":"message","id":"m1","message":{"role":"user","content":"x"}}"#);
        let hydrated =
            hydrate_entry_assets(&entry, Path::new("does-not-matter"), "sess-a").unwrap();
        assert_eq!(hydrated, entry);
    }
}
