//! 资源路由：会话图片资产与工作区视频流（`GET /session/asset`、`GET /workspace/stream`）。
//!
//! 这两条路由由 `<img>` / `<video>` 直接引用，浏览器带不了 `Authorization` 头，Node 端因此
//! 在 `auth.rs` 的路径白名单上额外接受 `?token=`。响应形状逐字对齐 `server.ts:1986-2015`
//! （资产）与 `server.ts:1716-1778`（视频），契约由 `tests/assets_contract.rs` 与
//! `fixtures/assets/` 守住。
//!
//! 与 Node 的两处刻意对齐，别"顺手修掉"：
//! - `file` 只取 `split("/")` 的前两段，第三段起被忽略（`a/b/c.png` 读的是 `assets/a/b`）；
//! - Range 的 `bytes=-N` 是 `0..=N` 而不是尾部 N 字节——Node 的 `parseByteRange` 就是这么写的。

use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{RawQuery, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use meow_protocol::ErrorBody;
use meow_store::js::trim_js;
use tokio_stream::wrappers::ReceiverStream;

use crate::{AppState, json_response};

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/session/asset", get(session_asset))
        .route("/workspace/stream", get(workspace_stream))
}

// ---------------------------------------------------------------------------
// GET /session/asset
// ---------------------------------------------------------------------------

/// 会话图片资产：`?file=<sessionId>/<fileName>`，读 `<sessions>/assets/<sessionId>/<fileName>`。
async fn session_asset(State(state): State<AppState>, RawQuery(query): RawQuery) -> Response {
    let file = trim_js(&query_param(query.as_deref(), "file").unwrap_or_default()).to_owned();
    // Node 的 `const [sessionId, fileName] = file.split("/")`：只解构前两段，多余的段被静默忽略。
    // 这不是漏洞：后两段只可能落在 assets/<sessionId>/<fileName> 里，读不到别处的文件。
    let mut segments = file.split('/');
    let session_id = segments.next().unwrap_or_default();
    let Some(file_name) = segments.next() else {
        return invalid_asset_reference();
    };
    if session_id.is_empty()
        || file_name.is_empty()
        || file.contains("..")
        // 两段都必须是纯文件名：反斜杠与点段在这里被挡掉（Windows 的 basename 同时认 `/` 与 `\`）
        || node_basename(session_id) != session_id
        || node_basename(file_name) != file_name
    {
        return invalid_asset_reference();
    }

    let path = state
        .inner
        .catalog
        .sessions_dir()
        .join("assets")
        .join(session_id)
        .join(file_name);
    // 所有 IO 都是阻塞的：meow-server 没开 tokio 的 fs feature，统一丢给阻塞线程池
    let read = tokio::task::spawn_blocking(move || std::fs::read(path)).await;
    let Ok(Ok(bytes)) = read else {
        // 读不到（不存在 / 是目录 / 无权限）一律 404：Node 的 `readFile` 失败也只有这一种回应
        return json_response(
            StatusCode::NOT_FOUND,
            &ErrorBody::new("not_found", "Asset not found."),
        );
    };
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, mime_for_file(file_name))
        .header(header::CONTENT_LENGTH, bytes.len())
        .header(header::CACHE_CONTROL, "private, max-age=86400")
        .body(Body::from(bytes))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

fn invalid_asset_reference() -> Response {
    json_response(
        StatusCode::BAD_REQUEST,
        &ErrorBody::new("invalid_request", "file must be <sessionId>/<fileName>."),
    )
}

// ---------------------------------------------------------------------------
// GET /workspace/stream
// ---------------------------------------------------------------------------

/// 视频流：`?path=<相对或绝对路径>&sessionId=<会话>`，按 Range 分段返回。
async fn workspace_stream(
    State(state): State<AppState>,
    headers: HeaderMap,
    RawQuery(query): RawQuery,
) -> Response {
    let session_param = query_param(query.as_deref(), "sessionId");
    // `searchParams.get("sessionId")?.trim() || undefined`：trim 后为空等于没传
    let session_id = session_param
        .as_deref()
        .map(trim_js)
        .filter(|value| !value.is_empty());

    let Some(workspace) = stream_workspace(&state, session_id).await else {
        return json_response(
            StatusCode::NOT_FOUND,
            &ErrorBody::new("no_session", "No active session."),
        );
    };

    let raw_path = query_param(query.as_deref(), "path").unwrap_or_default();
    let relative = trim_js(&raw_path).to_owned();
    if relative.is_empty() {
        return json_response(
            StatusCode::BAD_REQUEST,
            &ErrorBody::new("invalid_request", "path is required"),
        );
    }
    // 绝对路径直接用（展示视频不设工作区门槛）；相对路径按会话工作区解析并做边界校验，
    // junction / 符号链接逃逸由 resolve_within_workspace 用 realpath 挡下
    let file: PathBuf = if node_is_absolute(&relative) {
        PathBuf::from(&relative)
    } else {
        let target = relative.clone();
        let resolved = tokio::task::spawn_blocking(move || {
            meow_store::paths::resolve_within_workspace(&workspace, Path::new(&target))
        })
        .await;
        match resolved {
            Ok(Ok(path)) => path,
            _ => {
                return json_response(
                    StatusCode::BAD_REQUEST,
                    &ErrorBody::new("outside_workspace", "Path is outside the workspace."),
                );
            }
        }
    };

    let extension = node_extname(&file.to_string_lossy()).to_ascii_lowercase();
    // `path.extname(file).slice(1)`：去掉前导点再比对白名单
    if !STREAMABLE_VIDEO_EXTENSIONS.contains(&extension.trim_start_matches('.')) {
        return json_response(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            &ErrorBody::new(
                "unsupported_media_type",
                "Only mp4/webm/mov/m4v/ogv can be streamed.",
            ),
        );
    }

    let info = {
        let file = file.clone();
        tokio::task::spawn_blocking(move || std::fs::metadata(file)).await
    };
    let Ok(Ok(info)) = info else {
        return file_not_found();
    };
    // 空文件也当不存在：`<video>` 对 0 字节的 200 只会显示坏源，Node 同样是 404
    if !info.is_file() || info.len() == 0 {
        return file_not_found();
    }
    let size = info.len();

    let content_type = mime_for_file(&file.to_string_lossy());
    let range_header = headers
        .get(header::RANGE)
        .and_then(|value| value.to_str().ok());
    let range = parse_byte_range(range_header, size);
    if range == ByteRange::Invalid {
        // Node 对不可满足的范围回 416 + `bytes */<size>`，且不带 content-length
        return Response::builder()
            .status(StatusCode::RANGE_NOT_SATISFIABLE)
            .header(header::CONTENT_TYPE, content_type)
            .header(header::ACCEPT_RANGES, "bytes")
            .header(header::CACHE_CONTROL, "private, max-age=3600")
            .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
            .header(header::CONTENT_RANGE, format!("bytes */{size}"))
            .body(Body::empty())
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
    }

    let opened = {
        let file = file.clone();
        let start = match range {
            ByteRange::Partial { start, .. } => start,
            _ => 0,
        };
        tokio::task::spawn_blocking(move || -> std::io::Result<std::fs::File> {
            let mut handle = std::fs::File::open(file)?;
            if start > 0 {
                handle.seek(SeekFrom::Start(start))?;
            }
            Ok(handle)
        })
        .await
    };
    let Ok(Ok(handle)) = opened else {
        // stat 与 open 之间文件被删：Node 会直接断流，这里回 404 更可控
        return file_not_found();
    };
    let (status, length) = match range {
        ByteRange::Partial { start, end } => (StatusCode::PARTIAL_CONTENT, end - start + 1),
        _ => (StatusCode::OK, size),
    };
    let body = file_body(handle, length);
    let mut builder = Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CACHE_CONTROL, "private, max-age=3600")
        .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
        // 手动设：流式 body 的尺寸 axum 推算不出来
        .header(header::CONTENT_LENGTH, length);
    if let ByteRange::Partial { start, end } = range {
        builder = builder.header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{size}"));
    }
    builder
        .body(body)
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

fn file_not_found() -> Response {
    json_response(
        StatusCode::NOT_FOUND,
        &ErrorBody::new("not_found", "File not found."),
    )
}

/// 把已定位的同步文件句柄包成流式 body。meow-server 没开 tokio 的 fs feature，拿不到
/// `tokio::fs::File`，于是让一个阻塞线程按 64KB 读、经有界通道送：
/// - 通道满时 `blocking_send` 阻塞的是阻塞线程，客户端读得慢只会反压读盘，不会把视频读进内存；
/// - 客户端断开（切会话 / 关播放器）→ 接收端 drop → 发送失败 → 立即停止读盘，句柄随之释放。
fn file_body(mut handle: std::fs::File, length: u64) -> Body {
    const CHUNK_BYTES: usize = 64 * 1024;
    const CHANNEL_CAPACITY: usize = 4;
    let (sender, receiver) =
        tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(CHANNEL_CAPACITY);
    tokio::task::spawn_blocking(move || {
        let mut remaining = length;
        let mut buffer = vec![0u8; CHUNK_BYTES];
        while remaining > 0 {
            let want = remaining.min(CHUNK_BYTES as u64) as usize;
            match handle.read(&mut buffer[..want]) {
                Ok(0) => break,
                Ok(read) => {
                    remaining -= read as u64;
                    if sender
                        .blocking_send(Ok(Bytes::copy_from_slice(&buffer[..read])))
                        .is_err()
                    {
                        break;
                    }
                }
                Err(error) => {
                    let _ = sender.blocking_send(Err(error));
                    break;
                }
            }
        }
    });
    Body::from_stream(ReceiverStream::new(receiver))
}

/// 与会话契约同一条口径：Node 的 `resolveRuntime(sessionId)` 只认活跃 runtime（前台会话 +
/// 还在后台跑的会话），其余 sessionId 一律回落到前台 runtime。Rust 没有 runtime，用「会话
/// 目录里同 id 的会话文件」代表活跃会话：命中则用它的 cwd，否则回落到 `state.json` 指向的
/// 当前会话；当前会话也没有才算 `no_session`。
///
/// 已知偏差：会话文件存在、但 Node 那边既不是前台也不在后台跑的 sessionId，Node 会回落到
/// 前台 cwd，Rust 会命中文件里的 cwd。切走会话后旧会话的播放请求正落在这个缝隙里——Node
/// 会拿错工作区（通常 404），Rust 拿到正确的那份。录制只能表达 Node 的前台 / 回落两条路径，
/// 所以契约钉的是这两条。
async fn stream_workspace(state: &AppState, session_id: Option<&str>) -> Option<PathBuf> {
    let catalog = state.inner.catalog.clone();
    let sessions_dir = catalog.sessions_dir().to_path_buf();
    let workspace = state.inner.workspace.clone();
    let session_id = session_id.map(ToOwned::to_owned);
    tokio::task::spawn_blocking(move || {
        if let Some(id) = session_id.as_deref() {
            if let Some(summary) = catalog
                .list_sessions()
                .into_iter()
                .find(|summary| summary.id == id)
            {
                return Some(PathBuf::from(summary.cwd));
            }
        }
        meow_store::active_cwd(&sessions_dir, &workspace).map(PathBuf::from)
    })
    .await
    .ok()
    .flatten()
}

// ---------------------------------------------------------------------------
// Range 解析（逐字复刻 server.ts:566-580 的 parseByteRange）
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ByteRange {
    /// 整文件（头缺失或不匹配）。
    Whole,
    /// 范围不可满足 → 416。
    Invalid,
    Partial {
        start: u64,
        end: u64,
    },
}

/// `^bytes=(\d*)-(\d*)$`（先 trim）：
/// - 不匹配 → 整文件；`bytes=abc`、`bytes=0-3,5-6`、`Bytes=0-3` 都走这里；
/// - `-N` 语义是 `0..=N`（不是尾部 N 字节）；`-` = 整文件的 206；
/// - 两端用 JS Number 解析（正确舍入到 f64），溢出成 Infinity 即不可满足。
fn parse_byte_range(header: Option<&str>, size: u64) -> ByteRange {
    let text = trim_js(header.unwrap_or(""));
    let Some(rest) = text.strip_prefix("bytes=") else {
        return ByteRange::Whole;
    };
    let Some((start_text, end_text)) = rest.split_once('-') else {
        return ByteRange::Whole;
    };
    if !start_text.bytes().all(|byte| byte.is_ascii_digit())
        || !end_text.bytes().all(|byte| byte.is_ascii_digit())
    {
        return ByteRange::Whole;
    }
    let last = size.saturating_sub(1) as f64;
    let start = if start_text.is_empty() {
        0.0
    } else {
        js_number(start_text)
    };
    let end = if end_text.is_empty() {
        last
    } else {
        js_number(end_text).min(last)
    };
    if !start.is_finite() || !end.is_finite() || start > end || start >= size as f64 {
        return ByteRange::Invalid;
    }
    ByteRange::Partial {
        start: start as u64,
        end: end as u64,
    }
}

/// `Number(text)`：只含 ASCII 数字，正确舍入到 f64（与 V8 同一套十进制转二进制）。
fn js_number(text: &str) -> f64 {
    text.parse::<f64>().unwrap_or(f64::NAN)
}

// ---------------------------------------------------------------------------
// Node 的路径语义小助手
// ---------------------------------------------------------------------------

/// `path.basename()`：Windows 上 `\` 与 `/` 都是分隔符，`C:` 这类盘符前缀会被剥掉；
/// 其它平台只认 `/`。
fn node_basename(value: &str) -> &str {
    let value = strip_drive_prefix(value);
    let trimmed = value.trim_end_matches(is_path_separator);
    match trimmed.rfind(is_path_separator) {
        Some(index) => &trimmed[index + 1..],
        None => trimmed,
    }
}

/// `path.extname()`：返回含前导点的扩展名。`".mp4"`（点开头）、`"a."`（点后无字符）
/// 等边界与 Node 的扫描算法一致。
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

/// `"C:xxxx"` 的盘符前缀：`path.win32` 的 basename / extname 都从第 3 个字符开始扫。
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

/// `path.isAbsolute()`：Windows 上「盘符 + 分隔符」或「任意前导分隔符（含 UNC / 根相对）」
/// 都算绝对；`"C:x"` 不是。其它平台只看前导 `/`。
fn node_is_absolute(value: &str) -> bool {
    let bytes = value.as_bytes();
    if cfg!(windows) {
        if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            return bytes
                .get(2)
                .is_some_and(|byte| *byte == b'/' || *byte == b'\\');
        }
        return matches!(bytes.first(), Some(b'/') | Some(b'\\'));
    }
    bytes.first() == Some(&b'/')
}

// ---------------------------------------------------------------------------
// MIME 表 / 查询参数解析
// ---------------------------------------------------------------------------

/// 可流式播放的视频扩展名（小写、不含点），与 Node 的 `STREAMABLE_VIDEO_EXTENSIONS` 一致。
const STREAMABLE_VIDEO_EXTENSIONS: [&str; 5] = ["mp4", "webm", "mov", "m4v", "ogv"];

/// 预览与插件 UI 共用的 MIME 映射：完整照抄 `server.ts:524-555`，未知扩展名落
/// `application/octet-stream`。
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

/// `url.searchParams.get(name)` 的等价物：同名键取第一个，`+` 是空格，`%XX` 解成字节。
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

/// 与 auth.rs 同一套表单解码：非法百分号序列原样保留（WHATWG 的 `percent-decode`）。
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn byte_ranges_match_the_node_parser() {
        // 不匹配 → 整文件
        assert_eq!(parse_byte_range(None, 13), ByteRange::Whole);
        assert_eq!(parse_byte_range(Some(""), 13), ByteRange::Whole);
        assert_eq!(parse_byte_range(Some("bytes=abc"), 13), ByteRange::Whole);
        assert_eq!(parse_byte_range(Some("Bytes=0-3"), 13), ByteRange::Whole);
        assert_eq!(
            parse_byte_range(Some("bytes=0-3,5-6"), 13),
            ByteRange::Whole
        );
        assert_eq!(parse_byte_range(Some("bytes= 0-3"), 13), ByteRange::Whole);
        // 常规区间
        assert_eq!(
            parse_byte_range(Some("bytes=0-3"), 13),
            ByteRange::Partial { start: 0, end: 3 }
        );
        assert_eq!(
            parse_byte_range(Some("bytes=5-"), 13),
            ByteRange::Partial { start: 5, end: 12 }
        );
        assert_eq!(
            parse_byte_range(Some("  bytes=0-3  "), 13),
            ByteRange::Partial { start: 0, end: 3 }
        );
        // Node 的怪癖：`-N` 是 0..=N，不是尾 N 字节；`-0` 是第一字节；`-` 是整文件的 206
        assert_eq!(
            parse_byte_range(Some("bytes=-5"), 13),
            ByteRange::Partial { start: 0, end: 5 }
        );
        assert_eq!(
            parse_byte_range(Some("bytes=-0"), 13),
            ByteRange::Partial { start: 0, end: 0 }
        );
        assert_eq!(
            parse_byte_range(Some("bytes=-"), 13),
            ByteRange::Partial { start: 0, end: 12 }
        );
        // 超出尺寸的 end 被夹到 size-1；巨大的 start 不可满足
        assert_eq!(
            parse_byte_range(Some("bytes=0-99999999999999999999"), 13),
            ByteRange::Partial { start: 0, end: 12 }
        );
        assert_eq!(
            parse_byte_range(Some("bytes=99999999999999999999-"), 13),
            ByteRange::Invalid
        );
        assert_eq!(parse_byte_range(Some("bytes=13-"), 13), ByteRange::Invalid);
        assert_eq!(parse_byte_range(Some("bytes=5-2"), 13), ByteRange::Invalid);
        assert_eq!(
            parse_byte_range(Some("bytes=12-"), 13),
            ByteRange::Partial { start: 12, end: 12 }
        );
        // 溢出成 Infinity（400 位数字）与 Node 的 Number 一致：不可满足
        let huge = format!("bytes={}-", "9".repeat(400));
        assert_eq!(
            parse_byte_range(Some(huge.as_str()), 13),
            ByteRange::Invalid
        );
    }

    #[test]
    fn basename_and_extname_follow_path_win32() {
        assert_eq!(node_basename("pic.png"), "pic.png");
        assert_eq!(node_basename("a/b"), "b");
        assert_eq!(node_basename("."), ".");
        assert_eq!(node_extname("pic.png"), ".png");
        assert_eq!(node_extname("a.b.MP4"), ".MP4");
        assert_eq!(node_extname(".mp4"), "");
        assert_eq!(node_extname("noext"), "");
        assert_eq!(node_extname("a."), ".");
        assert_eq!(node_extname("a.."), ".");
        assert_eq!(node_extname("..."), ".");
        if cfg!(windows) {
            assert_eq!(node_basename("a\\b"), "b");
            assert_eq!(node_basename("C:"), "");
            assert_eq!(node_basename("C:a"), "a");
            assert_eq!(node_extname("C:.mp4"), "");
            assert_eq!(node_extname("a\\b.MP4"), ".MP4");
        }
    }

    #[test]
    fn is_absolute_matches_path_win32() {
        if cfg!(windows) {
            assert!(node_is_absolute("C:/x"));
            assert!(node_is_absolute("C:\\x"));
            assert!(node_is_absolute("/x"));
            assert!(node_is_absolute("\\x"));
            assert!(node_is_absolute("\\\\server\\share\\x"));
            assert!(!node_is_absolute("C:x"));
            assert!(!node_is_absolute("C:"));
            assert!(!node_is_absolute("x"));
        } else {
            assert!(node_is_absolute("/x"));
            assert!(!node_is_absolute("\\x"));
        }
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
    fn query_params_follow_url_search_params() {
        assert_eq!(
            query_param(Some("file=%E4%B8%AD+%E6%96%87.png&file=second"), "file").as_deref(),
            Some("中 文.png")
        );
        assert_eq!(query_param(Some("path"), "path").as_deref(), Some(""));
        assert_eq!(query_param(None, "file"), None);
        assert_eq!(
            query_param(Some("file=100%25"), "file").as_deref(),
            Some("100%")
        );
    }
}
