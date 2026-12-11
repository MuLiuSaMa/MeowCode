//! 工作区文件路由：目录浏览、文本读取、原始字节（`/workspace/dir|file|raw`）。
//!
//! 对齐 `src/server/server.ts:1595-1712`：
//! - 工作区一律取当前会话的 cwd（`meow_store::current_cwd`，与规则 / 架构图 / Git 同一口径），
//!   没有活动会话三条路由都回 404 `no_session` / `No active session.`；
//! - `path` 查询参数先 `trim()`（`\`/workspace/dir\` 空串等价 `"."`，`file` / `raw` 空串
//!   回 400 `path is required`）；相对路径走 `meow_store::paths::resolve_within_workspace`
//!   （realpath 之后判边界，junction / 符号链接逃逸同样被挡），越界 400 `outside_workspace`；
//! - `/workspace/dir` 只列直接子项（`readdir withFileTypes`，不递归），每项
//!   `{ name, path, dir }`；排序**目录优先**，再按
//!   `localeCompare(name, undefined, { sensitivity: "base" })`；响应路径统一正斜杠；
//!   目录读失败（不存在 / 是文件 / 无权限）一律 404 `Directory not found.`；
//! - `/workspace/file` 1MB 上限、前 8192 字节含 NUL 判二进制；内容按 UTF-8 解码
//!   （坏字节还原成 U+FFFD，与 `buffer.toString("utf8")` 的 WHATWG 规则一致）；
//! - `/workspace/raw` 20MB 上限，base64 传输，MIME 表照抄 `server.ts:524-555` 的
//!   `MIME_BY_EXT`。
//!
//! 展示路径逐字复刻 `src/agent/paths.ts` 的 `displayPath()`（`display_path`）：先按词法
//! 相对路径（Windows 不区分大小写），失败再按 canonical 路径算一次，都在工作区外就回绝对
//! 路径——包括「工作区根下 `..` 开头的名字」这种怪癖（`path.relative` 的结果以 `..` 开头
//! 会被 `containsLexically` 判成越界，于是展示成绝对路径）。`/workspace/dir` 会再把反斜杠
//! 换成 `/`；`file` / `raw` 保留 Windows 反斜杠。
//!
//! 排序的已知偏差：Node 的 `localeCompare` 用的 locale 是 `undefined`，即**宿主默认
//! locale**（本机 zh-CN），Rust 这边钉死 ICU 的 `en`（与 `meow-marketplace` 同一口径），
//! 强度钉在 primary（等价 `sensitivity: "base"`：只比基字母，忽略大小写 / 变音）。
//! 纯 ASCII 名字在 en / zh-CN 下顺序一致；**汉字与拉丁字母混排时不一致**——zh 的
//! collation 重排把汉字排在拉丁字母前，en 排在最后。所以契约 fixtures 里 CJK 与 ASCII
//! 放在不同的排序组（目录 vs 文件），比较只发生在同组内；模块单测会钉死 en 下的表现。
//!
//! 契约：`meowcode-rs/fixtures/workspace/`（Node 录制）+ `tests/workspace_contract.rs`。

use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};

use axum::Router;
use axum::extract::{RawQuery, State};
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::get;
use icu_collator::options::{CollatorOptions, Strength};
use icu_collator::preferences::{CollationCaseFirst, CollationNumericOrdering};
use icu_collator::{Collator, CollatorBorrowed, CollatorPreferences};
use icu_locale_core::locale;
use meow_protocol::ErrorBody;
use meow_store::js::trim_js;
use serde::Serialize;

use crate::{AppState, json_response};

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/workspace/dir", get(workspace_dir))
        .route("/workspace/file", get(workspace_file))
        .route("/workspace/raw", get(workspace_raw))
}

// ---------------------------------------------------------------------------
// 响应形状（键序就是契约：比的是序列化后的字符串）
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct DirResponse {
    path: String,
    entries: Vec<DirEntry>,
}

#[derive(Serialize)]
struct DirEntry {
    name: String,
    path: String,
    dir: bool,
}

#[derive(Serialize)]
struct FileResponse {
    path: String,
    content: String,
}

#[derive(Serialize)]
struct RawResponse {
    path: String,
    mime: &'static str,
    size: u64,
    #[serde(rename = "contentBase64")]
    content_base64: String,
}

// ---------------------------------------------------------------------------
// GET /workspace/dir
// ---------------------------------------------------------------------------

async fn workspace_dir(State(state): State<AppState>, RawQuery(query): RawQuery) -> Response {
    let Some(cwd) = active_cwd(&state).await else {
        return no_session();
    };
    // `relative || "."`：缺省、空串、纯空白都等价于工作区根
    let relative = path_param(query.as_deref()).unwrap_or_default();
    let relative = if relative.is_empty() {
        ".".to_owned()
    } else {
        relative
    };

    let listing = {
        let cwd = cwd.clone();
        tokio::task::spawn_blocking(move || list_dir(&cwd, &relative)).await
    };
    match listing {
        Ok(Ok(body)) => json_response(StatusCode::OK, &body),
        Ok(Err(DirFailure::Outside)) => outside_workspace(),
        // readdir / dirent 读取失败：Node 的 try/catch 一律回 404（含「路径是文件」）
        Ok(Err(DirFailure::NotFound)) | Err(_) => directory_not_found(),
    }
}

enum DirFailure {
    Outside,
    NotFound,
}

/// 列一层目录：解析边界 → readdir → 目录优先 + primary 强度名字排序。
/// 返回的字符串路径已按 Node 的口径处理：条目路径替换成正斜杠，`path` 字段同理。
fn list_dir(cwd: &str, relative: &str) -> Result<DirResponse, DirFailure> {
    let dir = meow_store::paths::resolve_within_workspace(Path::new(cwd), Path::new(relative))
        .map_err(|_| DirFailure::Outside)?;

    let read = std::fs::read_dir(&dir).map_err(|_| DirFailure::NotFound)?;
    let mut items: Vec<(String, bool)> = Vec::new();
    for entry in read {
        let entry = entry.map_err(|_| DirFailure::NotFound)?;
        let name = entry.file_name().to_string_lossy().into_owned();
        // `dirent.isDirectory()` 不跟随符号链接：symlink 到目录的条目 dir=false
        let is_dir = entry
            .file_type()
            .map_err(|_| DirFailure::NotFound)?
            .is_dir();
        items.push((name, is_dir));
    }
    // `Number(b.dir) - Number(a.dir) || a.localeCompare(b.name, …{ sensitivity: "base" })`
    // JS 的 sort 是稳定的，Rust 的 sort_by 同样稳定：primary 相等的名字保持 readdir 顺序
    let collator = base_sensitivity_collator();
    items.sort_by(|left, right| {
        right
            .1
            .cmp(&left.1)
            .then_with(|| collator.compare(&left.0, &right.0))
    });

    let entries = items
        .into_iter()
        .map(|(name, is_dir)| DirEntry {
            path: display_path(cwd, &dir.join(&name)).replace('\\', "/"),
            name,
            dir: is_dir,
        })
        .collect();
    Ok(DirResponse {
        path: display_path(cwd, &dir).replace('\\', "/"),
        entries,
    })
}

// ---------------------------------------------------------------------------
// GET /workspace/file
// ---------------------------------------------------------------------------

async fn workspace_file(State(state): State<AppState>, RawQuery(query): RawQuery) -> Response {
    let Some(cwd) = active_cwd(&state).await else {
        return no_session();
    };
    let Some(relative) = path_param(query.as_deref()).filter(|value| !value.is_empty()) else {
        return invalid_request("path is required");
    };

    let read = {
        let cwd = cwd.clone();
        tokio::task::spawn_blocking(move || read_text_file(&cwd, &relative)).await
    };
    match read {
        Ok(Ok(body)) => json_response(StatusCode::OK, &body),
        Ok(Err(failure)) => file_failure(failure, "File is larger than 1 MB."),
        Err(_) => file_not_found(),
    }
}

// ---------------------------------------------------------------------------
// GET /workspace/raw
// ---------------------------------------------------------------------------

async fn workspace_raw(State(state): State<AppState>, RawQuery(query): RawQuery) -> Response {
    let Some(cwd) = active_cwd(&state).await else {
        return no_session();
    };
    let Some(relative) = path_param(query.as_deref()).filter(|value| !value.is_empty()) else {
        return invalid_request("path is required");
    };

    let read = {
        let cwd = cwd.clone();
        tokio::task::spawn_blocking(move || read_raw_file(&cwd, &relative)).await
    };
    match read {
        Ok(Ok(body)) => json_response(StatusCode::OK, &body),
        Ok(Err(failure)) => file_failure(failure, "File is larger than 20 MB."),
        Err(_) => file_not_found(),
    }
}

enum FileFailure {
    Outside,
    NotFound,
    NotAFile,
    TooLarge,
    Binary,
}

const TEXT_FILE_LIMIT: u64 = 1_000_000;
const RAW_FILE_LIMIT: u64 = 20_000_000;
/// `buffer.subarray(0, 8192).includes(0)` 的窗口大小。
const BINARY_SNIFF_BYTES: usize = 8192;

/// `/workspace/file` 的读路径，顺序与 Node 完全一致：
/// stat 失败 404 → 非文件 400 → 超 1MB 413 → read 失败 404 → 前 8192 字节含 NUL 415。
fn read_text_file(cwd: &str, relative: &str) -> Result<FileResponse, FileFailure> {
    let (file, _, bytes) = read_whole_file(cwd, relative, TEXT_FILE_LIMIT)?;
    if bytes[..bytes.len().min(BINARY_SNIFF_BYTES)].contains(&0) {
        return Err(FileFailure::Binary);
    }
    Ok(FileResponse {
        path: display_path(cwd, &file),
        content: String::from_utf8_lossy(&bytes).into_owned(),
    })
}

fn read_raw_file(cwd: &str, relative: &str) -> Result<RawResponse, FileFailure> {
    let (file, size, bytes) = read_whole_file(cwd, relative, RAW_FILE_LIMIT)?;
    Ok(RawResponse {
        path: display_path(cwd, &file),
        mime: mime_for_file(&file.to_string_lossy()),
        // Node 用的 `info.size`（stat 的字节数），不是 buffer.length
        size,
        content_base64: base64_standard(&bytes),
    })
}

/// 解析边界 → stat → 大小上限 → 读全部字节。返回（解析后的绝对路径, stat 大小, 内容）。
fn read_whole_file(
    cwd: &str,
    relative: &str,
    limit: u64,
) -> Result<(PathBuf, u64, Vec<u8>), FileFailure> {
    let file = meow_store::paths::resolve_within_workspace(Path::new(cwd), Path::new(relative))
        .map_err(|_| FileFailure::Outside)?;
    let info = std::fs::metadata(&file).map_err(|_| FileFailure::NotFound)?;
    // `stat` 跟随符号链接：链接到目录的路径同样不是文件
    if !info.is_file() {
        return Err(FileFailure::NotAFile);
    }
    let size = info.len();
    if size > limit {
        return Err(FileFailure::TooLarge);
    }
    let bytes = std::fs::read(&file).map_err(|_| FileFailure::NotFound)?;
    Ok((file, size, bytes))
}

fn file_failure(failure: FileFailure, too_large_message: &str) -> Response {
    match failure {
        FileFailure::Outside => outside_workspace(),
        FileFailure::NotFound => file_not_found(),
        FileFailure::NotAFile => json_response(
            StatusCode::BAD_REQUEST,
            &ErrorBody::new("not_a_file", "Path is not a file."),
        ),
        FileFailure::TooLarge => json_response(
            StatusCode::PAYLOAD_TOO_LARGE,
            &ErrorBody::new("file_too_large", too_large_message),
        ),
        FileFailure::Binary => json_response(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            &ErrorBody::new("binary_file", "Binary files are not supported."),
        ),
    }
}

// ---------------------------------------------------------------------------
// 共享错误形状（↔ sendError）
// ---------------------------------------------------------------------------

fn no_session() -> Response {
    json_response(
        StatusCode::NOT_FOUND,
        &ErrorBody::new("no_session", "No active session."),
    )
}

fn outside_workspace() -> Response {
    json_response(
        StatusCode::BAD_REQUEST,
        &ErrorBody::new("outside_workspace", "Path is outside the workspace."),
    )
}

fn directory_not_found() -> Response {
    json_response(
        StatusCode::NOT_FOUND,
        &ErrorBody::new("not_found", "Directory not found."),
    )
}

fn file_not_found() -> Response {
    json_response(
        StatusCode::NOT_FOUND,
        &ErrorBody::new("not_found", "File not found."),
    )
}

fn invalid_request(message: &str) -> Response {
    json_response(
        StatusCode::BAD_REQUEST,
        &ErrorBody::new("invalid_request", message),
    )
}

/// `runtime.current?.cwd`（含 Node 启动时的「工作区里最近更新的会话」回落）：
/// 真的没有活动会话时三条路由才回 404。读盘是阻塞 IO，丢给阻塞线程池。
async fn active_cwd(state: &AppState) -> Option<String> {
    let sessions_dir = state.inner.catalog.sessions_dir().to_path_buf();
    let workspace = state.inner.workspace.clone();
    tokio::task::spawn_blocking(move || meow_store::active_cwd(&sessions_dir, &workspace))
        .await
        .ok()
        .flatten()
}

// ---------------------------------------------------------------------------
// displayPath（逐字复刻 src/agent/paths.ts:158-168）
// ---------------------------------------------------------------------------

/// `displayPath(workspace, target)`：工作区内的路径展示成相对路径（`""` → `"."`），
/// 词法 / canonical 两次都判不进来时回绝对路径。
fn display_path(workspace: &str, target: &Path) -> String {
    let base = resolve_absolute(Path::new(workspace));
    let resolved = resolve_absolute(target);
    if contains_lexically(&base, &resolved) {
        return relative_or_dot(&base, &resolved);
    }
    // 短路径 / junction 工作区：目标已被 realpath 展开，按真实路径重新算相对位置
    let real_base = canonical_path_sync(&base);
    let real_resolved = canonical_path_sync(&resolved);
    if contains_lexically(&real_base, &real_resolved) {
        return relative_or_dot(&real_base, &real_resolved);
    }
    resolved.to_string_lossy().into_owned()
}

fn relative_or_dot(base: &Path, target: &Path) -> String {
    let relative = relative_js(base, target);
    if relative.is_empty() {
        ".".to_owned()
    } else {
        relative
    }
}

/// `containsLexically`（`src/agent/paths.ts:28-31`）：`path.relative` 的结果为空、且不以
/// `..` 开头、也不是绝对路径。`startsWith("..")` 是**字符串级**判断——工作区根下名字以
/// `..` 开头的文件（如 `..foo`）会被判成"越界"，`displayPath` 于是回绝对路径。
fn contains_lexically(base: &Path, target: &Path) -> bool {
    let relative = relative_js(base, target);
    relative.is_empty() || (!relative.starts_with("..") && !Path::new(&relative).is_absolute())
}

/// `path.relative(base, target)`：两侧都是 [`resolve_absolute`] 归一化的绝对路径。
/// Windows 上整体不区分大小写（Node 的 win32 实现把两侧都 `toLowerCase()` 再逐段比）；
/// 其它平台逐段精确比较。分隔符用平台原生形式（Windows `\`，其它 `/`）。
fn relative_js(base: &Path, target: &Path) -> String {
    let base_parts: Vec<Component<'_>> = base.components().collect();
    let target_parts: Vec<Component<'_>> = target.components().collect();
    let mut common = 0;
    while common < base_parts.len()
        && common < target_parts.len()
        && component_eq_js(base_parts[common], target_parts[common])
    {
        common += 1;
    }
    let mut parts: Vec<String> = Vec::new();
    for _ in common..base_parts.len() {
        parts.push("..".to_owned());
    }
    for component in &target_parts[common..] {
        parts.push(component.as_os_str().to_string_lossy().into_owned());
    }
    let separator = if cfg!(windows) { '\\' } else { '/' };
    parts.join(&separator.to_string())
}

fn component_eq_js(left: Component<'_>, right: Component<'_>) -> bool {
    if cfg!(windows) {
        left.as_os_str().to_string_lossy().to_lowercase()
            == right.as_os_str().to_string_lossy().to_lowercase()
    } else {
        left == right
    }
}

/// `canonicalPathSync`（`src/agent/paths.ts:37-53`）：realpath 展开 8.3 短名与 junction；
/// 尾部尚不存在的路径向上找到最近存在的祖先再拼回去；非 ENOENT 的错误回退词法路径。
fn canonical_path_sync(value: &Path) -> PathBuf {
    let resolved = resolve_absolute(value);
    let mut missing: Vec<OsString> = Vec::new();
    let mut current = resolved.clone();
    loop {
        match std::fs::canonicalize(&current) {
            Ok(real) => {
                let mut out = real;
                for segment in missing.iter().rev() {
                    out.push(segment);
                }
                return out;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let Some(parent) = current.parent().map(Path::to_path_buf) else {
                    return resolved;
                };
                if parent == current {
                    return resolved;
                }
                let Some(name) = current.file_name() else {
                    return resolved;
                };
                missing.push(name.to_os_string());
                current = parent;
            }
            Err(_) => return resolved,
        }
    }
}

/// `path.resolve(value)` 的子集：绝对路径原样归一化，相对路径接当前目录，消解 `.` / `..`。
fn resolve_absolute(path: &Path) -> PathBuf {
    let base = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(path)
    };
    let mut out = PathBuf::new();
    for component in base.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

// ---------------------------------------------------------------------------
// 排序：`localeCompare(..., { sensitivity: "base" })`
// ---------------------------------------------------------------------------

/// `new Intl.Collator("en", { sensitivity: "base" })`：强度 primary（只比基字母；
/// ECMA-402 的 base = Strength::Primary + caseLevel off）。caseFirst / numeric 显式关掉，
/// 与 `meow-marketplace` 的口径保持一致（en 的默认值本来就是 false）。
fn base_sensitivity_collator() -> CollatorBorrowed<'static> {
    let mut preferences = CollatorPreferences::from(&locale!("en"));
    preferences.case_first = Some(CollationCaseFirst::False);
    preferences.numeric_ordering = Some(CollationNumericOrdering::False);
    // `CollatorOptions` 是 non_exhaustive：只能默认构造后逐字段改
    let mut options = CollatorOptions::default();
    options.strength = Some(Strength::Primary);
    Collator::try_new(preferences, options).expect("the baked en collator is always constructible")
}

// ---------------------------------------------------------------------------
// MIME 表（照抄 server.ts:524-555 的 MIME_BY_EXT，本模块自带一份）
// ---------------------------------------------------------------------------

/// 预览与插件 UI 共用的 MIME 映射：`MIME_BY_EXT[extname(file).slice(1).toLowerCase()]`，
/// 未知扩展名落 `application/octet-stream`。
fn mime_for_file(file: &str) -> &'static str {
    let extension = node_extname(file);
    match extension
        .trim_start_matches('.')
        .to_ascii_lowercase()
        .as_str()
    {
        "html" | "htm" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "json" => "application/json; charset=utf-8",
        "txt" => "text/plain; charset=utf-8",
        "woff2" => "font/woff2",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "ico" => "image/x-icon",
        "svg" => "image/svg+xml",
        "avif" => "image/avif",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        "m4v" => "video/x-m4v",
        "ogv" => "video/ogg",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "ogg" => "audio/ogg",
        "m4a" => "audio/mp4",
        "flac" => "audio/flac",
        "pdf" => "application/pdf",
        _ => "application/octet-stream",
    }
}

/// `path.extname()`：返回含前导点的扩展名。`".mp4"`（点开头）、`"a."`（点后无字符）
/// 等边界与 Node 的扫描算法一致（与 `routes_assets.rs` 的同名实现同口径）。
fn node_extname(value: &str) -> String {
    let value = strip_drive_prefix(value);
    let component = match value.rfind(is_path_separator) {
        Some(index) => &value[index + 1..],
        None => value,
    };
    let Some(dot) = component.rfind('.') else {
        return String::new();
    };
    // 点就在组件开头（`".mp4"`、`"C:.mp4"` 的盘符前缀之后）：没有扩展名
    if dot == 0 {
        return String::new();
    }
    // `".."`：点前全是点、点在末尾且只有一个点在前 → 空串（Node 的 preDotState 规则）
    if component[..dot].bytes().all(|byte| byte == b'.') && dot + 1 == component.len() && dot == 1 {
        return String::new();
    }
    component[dot..].to_owned()
}

/// `"C:xxxx"` 的盘符前缀：`path.win32` 的 extname 从第 3 个字符开始扫。
fn strip_drive_prefix(value: &str) -> &str {
    if !cfg!(windows) {
        return value;
    }
    let bytes = value.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return &value[2..];
    }
    value
}

fn is_path_separator(character: char) -> bool {
    character == '/' || (cfg!(windows) && character == '\\')
}

// ---------------------------------------------------------------------------
// base64（`Buffer.prototype.toString("base64")`：标准字母表 + `=` 补齐）
// ---------------------------------------------------------------------------

fn base64_standard(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let first = u32::from(chunk[0]);
        let second = chunk.get(1).map(|byte| u32::from(*byte));
        let third = chunk.get(2).map(|byte| u32::from(*byte));
        out.push(ALPHABET[(first >> 2) as usize] as char);
        let middle = (first << 4) | (second.unwrap_or(0) >> 4);
        out.push(ALPHABET[(middle & 0x3f) as usize] as char);
        match (second, third) {
            (Some(second), Some(third)) => {
                let second_six = (second << 2) | (third >> 6);
                out.push(ALPHABET[(second_six & 0x3f) as usize] as char);
                out.push(ALPHABET[(third & 0x3f) as usize] as char);
            }
            (Some(second), None) => {
                out.push(ALPHABET[((second << 2) & 0x3f) as usize] as char);
                out.push('=');
            }
            // chunks(3) 只会产生 1~3 字节的块：1 字节时 second/third 都是 None
            _ => {
                out.push('=');
                out.push('=');
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// 查询参数（`url.searchParams.get(name)`：同名取第一个，`+` 是空格，`%XX` 解成字节）
// ---------------------------------------------------------------------------

/// `(get("path") ?? "").trim()`。`routes.rs` / `routes_assets.rs` 里同名函数是私有的，
/// 这条路由自带一份（与它们逐字同口径）。
fn path_param(query: Option<&str>) -> Option<String> {
    query_param(query, "path").map(|value| trim_js(&value).to_owned())
}

fn query_param(query: Option<&str>, name: &str) -> Option<String> {
    let query = query?;
    query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .find_map(|pair| {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            (percent_decode(&key.replace('+', " ")) == name)
                .then(|| percent_decode(&value.replace('+', " ")))
        })
}

/// 非法百分号序列原样保留（WHATWG 的 `percent-decode`）。
fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let high = hex_value(bytes[index + 1]);
            let low = hex_value(bytes[index + 2]);
            if let (Some(high), Some(low)) = (high, low) {
                out.push(high << 4 | low);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// 单元测试（不依赖 Node 录制；契约在 tests/workspace_contract.rs）
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::cmp::Ordering;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("meow-workspace-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // 临时目录本身可能经过 junction（Windows 的 Temp 常是软链），基准取真实路径
        std::fs::canonicalize(&dir).unwrap()
    }

    #[test]
    fn base64_matches_the_rfc4648_vectors() {
        assert_eq!(base64_standard(b""), "");
        assert_eq!(base64_standard(b"f"), "Zg==");
        assert_eq!(base64_standard(b"fo"), "Zm8=");
        assert_eq!(base64_standard(b"foo"), "Zm9v");
        assert_eq!(base64_standard(b"foob"), "Zm9vYg==");
        assert_eq!(base64_standard(b"fooba"), "Zm9vYmE=");
        assert_eq!(base64_standard(b"foobar"), "Zm9vYmFy");
        assert_eq!(base64_standard(&[0, 0, 0]), "AAAA");
        assert_eq!(base64_standard(&[0xff, 0xfe, 0xfd]), "//79");
    }

    #[test]
    fn mime_table_is_copied_whole() {
        assert_eq!(mime_for_file("a.PNG"), "image/png");
        assert_eq!(mime_for_file("a.jpeg"), "image/jpeg");
        assert_eq!(mime_for_file("a.woff2"), "font/woff2");
        assert_eq!(mime_for_file("a.m4a"), "audio/mp4");
        assert_eq!(mime_for_file("a.pdf"), "application/pdf");
        assert_eq!(mime_for_file("a.unknown"), "application/octet-stream");
        assert_eq!(mime_for_file("noext"), "application/octet-stream");
    }

    #[test]
    fn relative_follows_path_relative() {
        if cfg!(windows) {
            assert_eq!(
                relative_js(Path::new("C:\\ws"), Path::new("C:\\ws\\src\\a.ts")),
                "src\\a.ts"
            );
            // win32 的 relative 不区分大小写，但返回目标侧的大小写
            assert_eq!(
                relative_js(Path::new("c:\\ws"), Path::new("C:\\WS\\src")),
                "src"
            );
            assert_eq!(
                relative_js(Path::new("C:\\ws\\a"), Path::new("C:\\ws\\b")),
                "..\\b"
            );
            assert_eq!(
                relative_js(Path::new("C:\\ws\\a\\b"), Path::new("C:\\ws\\a\\c")),
                "..\\c"
            );
            assert_eq!(relative_js(Path::new("C:\\ws"), Path::new("C:\\ws")), "");
        } else {
            assert_eq!(
                relative_js(Path::new("/ws"), Path::new("/ws/src/a.ts")),
                "src/a.ts"
            );
            assert_eq!(relative_js(Path::new("/ws/a"), Path::new("/ws/b")), "../b");
            assert_eq!(relative_js(Path::new("/ws"), Path::new("/ws")), "");
        }
    }

    #[test]
    fn display_path_uses_relative_inside_and_absolute_outside() {
        let root = temp_dir("display");
        let nested = root.join("src").join("a.ts");
        std::fs::create_dir_all(nested.parent().unwrap()).unwrap();
        std::fs::write(&nested, "x").unwrap();
        let root_text = root.to_string_lossy().into_owned();

        assert_eq!(display_path(&root_text, &root), ".");
        let nested_display = display_path(&root_text, &nested);
        if cfg!(windows) {
            assert_eq!(nested_display, "src\\a.ts");
        } else {
            assert_eq!(nested_display, "src/a.ts");
        }

        // `..foo` 在根下：path.relative 的结果以 `..` 开头，containsLexically 判成越界，
        // displayPath 退化成绝对路径（Node 的怪癖，逐字复刻）
        let dotdot = root.join("..foo");
        std::fs::write(&dotdot, "x").unwrap();
        let displayed = display_path(&root_text, &dotdot);
        assert_eq!(displayed, dotdot.to_string_lossy());
    }

    #[test]
    fn query_params_follow_url_search_params() {
        assert_eq!(
            query_param(Some("path=%E4%B8%AD+%E6%96%87&path=second"), "path").as_deref(),
            Some("中 文")
        );
        assert_eq!(query_param(Some("path"), "path").as_deref(), Some(""));
        assert_eq!(query_param(None, "path"), None);
        assert_eq!(
            path_param(Some("path=+a.txt+")).as_deref(),
            Some("a.txt"),
            "(get ?? \"\").trim()"
        );
    }

    #[test]
    fn sorting_is_primary_strength_like_locale_compare_base() {
        // 大小写不敏感：Alpha 与 alpha 在 primary 强度下相等（JS 的 sort 稳定，保持原序）
        assert_eq!(
            base_sensitivity_collator().compare("Alpha", "alpha"),
            Ordering::Equal
        );
        // 基字母比较：alpha < Zeta（字节序会给出相反的结果）
        assert_eq!(
            base_sensitivity_collator().compare("alpha", "Zeta"),
            Ordering::Less
        );
        // en 的 collation 里汉字排在拉丁字母之后（zh-CN 相反，见模块文档的已知偏差）
        assert_eq!(
            base_sensitivity_collator().compare("中文", "Zeta"),
            Ordering::Greater
        );
    }
}
