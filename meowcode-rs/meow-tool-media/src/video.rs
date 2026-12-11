//! 视频输入（对齐 `src/agent/video.ts`）。
//!
//! 原生直传不可行：30MB 视频 ≈ 千万 token。所以只做三件事：
//!  - meta：ffprobe 读时长/分辨率/fps/音轨，**0 图**；
//!  - storyboard：区间内均匀取 9 帧拼成 3×3 联系表；
//!  - frames：指定时间点取 ≤4 帧，长边 2048。
//!
//! 与 Node 的差别只有一处是刻意的：`defaultLoader` 之外的一切都逐字节对齐，包括
//! 「ffprobe 输出是 `null` / streams 不是数组 / 帧率不是字符串」时冒出来的 V8 TypeError 文案 ——
//! 那三条会一路冒到 `executeTool` 的 catch，成为模型看到的 `output`，所以照抄。
//!
//! 外部依赖：系统 `ffmpeg` / `ffprobe`（可用 `MEOWCODE_FFMPEG` / `MEOWCODE_FFPROBE` 覆盖），
//! spawn 参数与 Node 完全一致 —— 契约 fixture 里钉死了每一次调用的 argv。

use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine;
use serde_json::{Map, Value, json};

use crate::js::{
    js_number, json_to_number, math_max, math_min, math_round, number_to_string, pad_start,
    string_to_number, to_fixed, trim_js, truthy, value_to_string,
};

/// storyboard 固定 9 帧（3×3）。
pub const STORYBOARD_FRAMES: usize = 9;
/// frames 模式最多 4 帧：再多就不如用 storyboard。
pub const MAX_FRAMES: usize = 4;
/// 联系表单元格长边：512px × 3 = 1536px，约 1.5k token。
const TILE_CELL_EDGE: u32 = 512;
/// 单帧长边。
const FRAME_EDGE: u32 = 2048;
/// 单次 ffmpeg/ffprobe 调用上限。
const RUN_TIMEOUT_MS: u64 = 120_000;
/// 视频文件体积上限（只是防呆：真正限制是解码时间）。
const MAX_VIDEO_BYTES: f64 = 4.0 * 1024.0 * 1024.0 * 1024.0;
/// 只留尾部：ffprobe 的 JSON 很小，ffmpeg 的进度输出没用。
const STDOUT_TAIL: usize = 200_000;
const STDERR_TAIL: usize = 20_000;

const INSTALL_HINT: &str = "ffmpeg was not found. Install it (Windows: winget install Gyan.FFmpeg; macOS: brew install ffmpeg) and make sure `ffmpeg` is on PATH, or set MEOWCODE_FFMPEG to the full path of the executable.";

/// 一次子进程调用的结果（`status` 为 `None` = 被杀 / 启动失败）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunResult {
    pub status: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

/// 可注入的进程执行器（测试用假实现，生产用 spawn）。
pub trait ProcessRunner {
    fn run(&self, command: &str, args: &[String]) -> RunResult;
}

/// 生产实现：spawn + 120s 超时 + 尾部截断。
#[derive(Debug, Default, Clone, Copy)]
pub struct DefaultRunner;

impl ProcessRunner for DefaultRunner {
    fn run(&self, command: &str, args: &[String]) -> RunResult {
        let mut builder = Command::new(command);
        builder
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // Node 用 `windowsHide: true`：控制台窗口不能闪。
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            builder.creation_flags(0x0800_0000);
        }

        let mut child = match builder.spawn() {
            Ok(child) => child,
            Err(error) => {
                // Node 的 `child.on("error")` 把 libuv 的错误码拼成 `spawn <cmd> ENOENT`
                return RunResult {
                    status: None,
                    stdout: String::new(),
                    stderr: spawn_error_message(command, &error),
                };
            }
        };

        let stdout_buffer = Arc::new(Mutex::new(String::new()));
        let stderr_buffer = Arc::new(Mutex::new(String::new()));
        let mut readers = Vec::new();
        if let Some(mut pipe) = child.stdout.take() {
            let buffer = Arc::clone(&stdout_buffer);
            readers.push(std::thread::spawn(move || {
                drain(&mut pipe, &buffer, STDOUT_TAIL);
            }));
        }
        if let Some(mut pipe) = child.stderr.take() {
            let buffer = Arc::clone(&stderr_buffer);
            readers.push(std::thread::spawn(move || {
                drain(&mut pipe, &buffer, STDERR_TAIL);
            }));
        }

        let started = Instant::now();
        let mut timed_out = false;
        let mut status: Option<i32> = None;
        loop {
            match child.try_wait() {
                Ok(Some(exit)) => {
                    status = exit.code();
                    break;
                }
                Ok(None) => {}
                Err(_) => break,
            }
            if started.elapsed() >= Duration::from_millis(RUN_TIMEOUT_MS) {
                timed_out = true;
                let _ = child.kill();
                let _ = child.wait();
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        for reader in readers {
            let _ = reader.join();
        }

        let stdout = take(&stdout_buffer);
        let mut stderr = take(&stderr_buffer);
        if timed_out {
            stderr.push_str(&format!("\n[timeout after {RUN_TIMEOUT_MS}ms]"));
        }
        RunResult {
            status,
            stdout,
            stderr,
        }
    }
}

fn spawn_error_message(command: &str, error: &std::io::Error) -> String {
    let code = match error.kind() {
        std::io::ErrorKind::NotFound => "ENOENT",
        std::io::ErrorKind::PermissionDenied => "EACCES",
        _ => "UNKNOWN",
    };
    format!("spawn {command} {code}")
}

/// 逐块解码并只留尾部（Node 是 `chunk.toString("utf8")` 后 `slice(-N)`）。
fn drain(pipe: &mut impl Read, buffer: &Arc<Mutex<String>>, tail: usize) {
    let mut chunk = [0u8; 8192];
    loop {
        match pipe.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(read) => {
                let text = String::from_utf8_lossy(&chunk[..read]).into_owned();
                let mut guard = buffer.lock().expect("输出缓冲锁不该中毒");
                guard.push_str(&text);
                let length = crate::js::utf16_len(&guard);
                if length > tail {
                    let skip = length - tail;
                    *guard = drop_utf16_prefix(&guard, skip);
                }
            }
        }
    }
}

fn take(buffer: &Arc<Mutex<String>>) -> String {
    buffer.lock().expect("输出缓冲锁不该中毒").clone()
}

/// 丢掉前 `count` 个 UTF-16 码元（不劈开代理对，与 JS `slice` 的行为一致）。
fn drop_utf16_prefix(text: &str, count: usize) -> String {
    let mut consumed = 0usize;
    let mut index = 0usize;
    for character in text.chars() {
        if consumed >= count {
            break;
        }
        consumed += character.len_utf16();
        index += character.len_utf8();
    }
    text[index..].to_owned()
}

/// ffmpeg 可执行文件：允许 `MEOWCODE_FFMPEG` 覆盖（便携版 / 非 PATH 安装）。
pub fn ffmpeg_path() -> String {
    std::env::var("MEOWCODE_FFMPEG")
        .ok()
        .map(|value| trim_js(&value).to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "ffmpeg".to_owned())
}

/// ffprobe 默认为 ffmpeg 同目录的同名工具。
pub fn ffprobe_path() -> String {
    let style = crate::nodepath::PathStyle::native();
    if let Ok(explicit) = std::env::var("MEOWCODE_FFPROBE") {
        let trimmed = trim_js(&explicit).to_owned();
        if !trimmed.is_empty() {
            return trimmed;
        }
    }
    let ffmpeg = ffmpeg_path();
    if ffmpeg == "ffmpeg" {
        return "ffprobe".to_owned();
    }
    let directory = crate::nodepath::dirname(style, &ffmpeg);
    let name = if cfg!(windows) {
        "ffprobe.exe"
    } else {
        "ffprobe"
    };
    crate::nodepath::join(style, &[&directory, name])
}

/// 解析 `"00:03.2"` / `"1:20.5"` / `"00:01:30"` / `"90"` / `"90.5"` 为秒。
pub fn parse_timestamp(value: &str) -> Option<f64> {
    let text = trim_js(value);
    if text.is_empty() {
        return None;
    }
    if is_plain_number(text) {
        return Some(string_to_number(text));
    }
    let parts: Vec<&str> = text.split(':').map(trim_js).collect();
    if parts.len() < 2 || parts.len() > 3 {
        return None;
    }
    let seconds = string_to_number(parts[parts.len() - 1]);
    let minutes = string_to_number(parts[parts.len() - 2]);
    let hours = if parts.len() == 3 {
        string_to_number(parts[0])
    } else {
        0.0
    };
    if ![seconds, minutes, hours]
        .iter()
        .all(|item| item.is_finite() && *item >= 0.0)
    {
        return None;
    }
    Some(hours * 3600.0 + minutes * 60.0 + seconds)
}

/// `/^\d+(?:\.\d+)?$/`：JS 的 `\d` 只认 ASCII 数字。
fn is_plain_number(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut index = 0usize;
    let mut integer_digits = 0usize;
    while index < bytes.len() && bytes[index].is_ascii_digit() {
        index += 1;
        integer_digits += 1;
    }
    if integer_digits == 0 {
        return false;
    }
    if index < bytes.len() && bytes[index] == b'.' {
        index += 1;
        let mut fraction_digits = 0usize;
        while index < bytes.len() && bytes[index].is_ascii_digit() {
            index += 1;
            fraction_digits += 1;
        }
        if fraction_digits == 0 {
            return false;
        }
    }
    index == bytes.len()
}

/// 秒 → `"mm:ss.s"`（帧时间戳展示用）。
pub fn format_timestamp(seconds: f64) -> String {
    let total = math_max(0.0, seconds);
    let hours = (total / 3600.0).floor();
    let minutes = ((total % 3600.0) / 60.0).floor();
    let secs = total % 60.0;
    let sec_text = pad_start(&to_fixed(secs, 1), 4, '0');
    if hours > 0.0 {
        format!(
            "{}:{}:{sec_text}",
            number_to_string(hours),
            pad_start(&number_to_string(minutes), 2, '0')
        )
    } else {
        format!(
            "{}:{sec_text}",
            pad_start(&number_to_string(minutes), 2, '0')
        )
    }
}

fn format_bytes(bytes: f64) -> String {
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    if bytes >= GIB {
        format!("{}GB", to_fixed(bytes / GIB, 1))
    } else if bytes >= MIB {
        format!("{}MB", to_fixed(bytes / MIB, 1))
    } else {
        format!(
            "{}KB",
            number_to_string(math_max(1.0, math_round(bytes / 1024.0)))
        )
    }
}

/// 确认 ffmpeg 可用：`<bin> -version` 退出码为 0 才算（比 `which` 可靠）。
pub fn has_ffmpeg(runner: &dyn ProcessRunner) -> bool {
    runner.run(&ffmpeg_path(), &["-version".to_owned()]).status == Some(0)
}

/// ffprobe JSON → 元信息。
#[derive(Debug, Clone, PartialEq)]
pub struct VideoMeta {
    pub duration_seconds: f64,
    /// `width` / `height` 原样保留：`video.width ?? 0` 不做数值强制转换，
    /// 万一 ffprobe 给了字符串，Node 会把字符串原样带进 JSON 与文案里。
    pub width: Value,
    pub height: Value,
    pub fps: Option<f64>,
    pub has_audio: bool,
    pub bytes: f64,
    pub video_codec: Option<Value>,
}

impl VideoMeta {
    /// 按 Node 的对象字面量顺序序列化（`durationSeconds, width, height, fps?, hasAudio, bytes, videoCodec?`）。
    pub fn to_value(&self) -> Value {
        let mut map = Map::new();
        map.insert(
            "durationSeconds".to_owned(),
            js_number(self.duration_seconds),
        );
        map.insert("width".to_owned(), self.width.clone());
        map.insert("height".to_owned(), self.height.clone());
        if let Some(fps) = self.fps {
            map.insert("fps".to_owned(), js_number(fps));
        }
        map.insert("hasAudio".to_owned(), json!(self.has_audio));
        map.insert("bytes".to_owned(), js_number(self.bytes));
        if let Some(codec) = &self.video_codec {
            map.insert("videoCodec".to_owned(), codec.clone());
        }
        Value::Object(map)
    }
}

/// `parseFfprobeJson`。`Err` 是 Node 在这条路径上抛出的 V8 TypeError 文案。
pub fn parse_ffprobe_json(raw: &str, bytes: f64) -> Result<Option<VideoMeta>, String> {
    let parsed: Value = match serde_json::from_str(raw) {
        Ok(value) => value,
        Err(_) => return Ok(None),
    };
    // `JSON.parse("null")` 之后 `payload.streams` 会抛 TypeError
    if parsed.is_null() {
        return Err("Cannot read properties of null (reading 'streams')".to_owned());
    }

    let streams = parsed.get("streams");
    let video = match streams {
        None | Some(Value::Null) => None,
        Some(Value::Array(items)) => items
            .iter()
            .find(|item| item.get("codec_type").and_then(Value::as_str) == Some("video"))
            .cloned(),
        // 非数组没有 `.find`
        Some(_) => return Err("payload.streams?.find is not a function".to_owned()),
    };
    let Some(video) = video else {
        return Ok(None);
    };

    let duration = match parsed
        .get("format")
        .and_then(|format| format.get("duration"))
    {
        None | Some(Value::Null) => 0.0,
        Some(value) => json_to_number(value),
    };

    let avg = video.get("avg_frame_rate").filter(|value| !value.is_null());
    let r_frame = video.get("r_frame_rate").filter(|value| !value.is_null());
    let rate = match (avg, r_frame) {
        (Some(value), _) => value.clone(),
        (None, Some(value)) => value.clone(),
        (None, None) => Value::String(String::new()),
    };
    let rate_text = match rate.as_str() {
        Some(text) => text,
        // 数字 / 对象没有 `.split`
        None => return Err("rate.split is not a function".to_owned()),
    };
    let numbers: Vec<f64> = rate_text.split('/').map(string_to_number).collect();
    let fps = match (numbers.first(), numbers.get(1)) {
        (Some(numerator), Some(denominator))
            if numerator.is_finite() && denominator.is_finite() && *denominator > 0.0 =>
        {
            Some(numerator / denominator)
        }
        _ => None,
    };
    // `fps && Number.isFinite(fps) ? { fps: Number(fps.toFixed(2)) } : {}`：0 被当作假值丢掉
    let fps = fps
        .filter(|value| *value != 0.0 && value.is_finite())
        .map(|value| string_to_number(&to_fixed(value, 2)));

    let has_audio = match streams {
        Some(Value::Array(items)) => items
            .iter()
            .any(|item| item.get("codec_type").and_then(Value::as_str) == Some("audio")),
        _ => false,
    };

    Ok(Some(VideoMeta {
        duration_seconds: if duration.is_finite() { duration } else { 0.0 },
        width: video
            .get("width")
            .filter(|value| !value.is_null())
            .cloned()
            .unwrap_or(json!(0)),
        height: video
            .get("height")
            .filter(|value| !value.is_null())
            .cloned()
            .unwrap_or(json!(0)),
        fps,
        has_audio,
        bytes,
        video_codec: video
            .get("codec_name")
            .filter(|value| truthy(value))
            .cloned(),
    }))
}

/// `describeVideoMeta`：`Video: <name> (<bits>)`。
pub fn describe_video_meta(name: &str, meta: &VideoMeta) -> String {
    let mut bits: Vec<String> = vec![
        format_timestamp(meta.duration_seconds),
        format!(
            "{}x{}",
            value_to_string(&meta.width),
            value_to_string(&meta.height)
        ),
    ];
    if let Some(fps) = meta.fps {
        if fps != 0.0 && !fps.is_nan() {
            bits.push(format!("{}fps", number_to_string(fps)));
        }
    }
    bits.push(if meta.has_audio {
        "audio: yes".to_owned()
    } else {
        "audio: no".to_owned()
    });
    bits.push(format_bytes(meta.bytes));
    if let Some(codec) = &meta.video_codec {
        bits.push(value_to_string(codec));
    }
    let bits: Vec<&str> = bits
        .iter()
        .map(String::as_str)
        .filter(|bit| !bit.is_empty())
        .collect();
    format!("Video: {name} ({})", bits.join(", "))
}

/// 一张附给模型的图片。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Image {
    pub data: String,
    pub mime_type: String,
}

impl Image {
    fn to_value(&self) -> Value {
        let mut map = Map::new();
        map.insert("data".to_owned(), json!(self.data));
        map.insert("mimeType".to_owned(), json!(self.mime_type));
        Value::Object(map)
    }
}

/// `VideoToolResult`：`ok:false` 只有 `output`；成功时按 `ok, output, images?, meta?` 排。
#[derive(Debug, Clone, PartialEq)]
pub struct VideoToolResult {
    pub ok: bool,
    pub output: String,
    pub images: Vec<Image>,
    pub meta: Option<VideoMeta>,
}

impl VideoToolResult {
    fn failure(output: String) -> Self {
        Self {
            ok: false,
            output,
            images: Vec::new(),
            meta: None,
        }
    }

    /// 直接入口的返回值形状（`images` 只在非空时出现，`meta` 只在有值时出现）。
    pub fn to_value(&self) -> Value {
        let mut map = Map::new();
        map.insert("ok".to_owned(), json!(self.ok));
        map.insert("output".to_owned(), json!(self.output));
        if !self.images.is_empty() {
            map.insert(
                "images".to_owned(),
                Value::Array(self.images.iter().map(Image::to_value).collect()),
            );
        }
        if let Some(meta) = &self.meta {
            map.insert("meta".to_owned(), meta.to_value());
        }
        Value::Object(map)
    }
}

/// `probe` 的失败分两种：可返回给模型的文案，与 Node 抛出去的异常。
enum ProbeError {
    Output(String),
    Thrown(String),
}

fn probe(file: &str, name: &str, runner: &dyn ProcessRunner) -> Result<VideoMeta, ProbeError> {
    let Ok(metadata) = std::fs::metadata(file) else {
        return Err(ProbeError::Output(format!("File not found: {name}")));
    };
    if !metadata.is_file() {
        return Err(ProbeError::Output(format!("File not found: {name}")));
    }
    let size = metadata.len() as f64;
    if size > MAX_VIDEO_BYTES {
        return Err(ProbeError::Output(format!(
            "{name} is {}, above the 4GB limit.",
            format_bytes(size)
        )));
    }
    if !has_ffmpeg(runner) {
        return Err(ProbeError::Output(INSTALL_HINT.to_owned()));
    }
    let result = runner.run(
        &ffprobe_path(),
        &[
            "-v".to_owned(),
            "error".to_owned(),
            "-print_format".to_owned(),
            "json".to_owned(),
            "-show_format".to_owned(),
            "-show_streams".to_owned(),
            file.to_owned(),
        ],
    );
    let meta = if result.status == Some(0) {
        parse_ffprobe_json(&result.stdout, size).map_err(ProbeError::Thrown)?
    } else {
        None
    };
    match meta {
        Some(meta) => Ok(meta),
        None => Err(ProbeError::Output(format!(
            "Could not probe {name} with ffprobe: {}",
            trim_and_slice(&result.stderr, "no media stream found", 400)
        ))),
    }
}

/// `(text || fallback).trim().slice(0, limit)`。
fn trim_and_slice(text: &str, fallback: &str, limit: usize) -> String {
    let source = if text.is_empty() { fallback } else { text };
    let trimmed = trim_js(source);
    take_utf16_head(trimmed, limit)
}

fn take_utf16_head(text: &str, limit: usize) -> String {
    let mut consumed = 0usize;
    let mut index = 0usize;
    for character in text.chars() {
        let width = character.len_utf16();
        if consumed + width > limit {
            break;
        }
        consumed += width;
        index += character.len_utf8();
    }
    text[..index].to_owned()
}

/// 临时工作目录：每次调用一个，finally 删掉。
fn with_temp_dir<T>(task: impl FnOnce(&str) -> Result<T, String>) -> Result<T, String> {
    let style = crate::nodepath::PathStyle::native();
    let base = std::env::temp_dir().to_string_lossy().into_owned();
    let directory =
        crate::nodepath::join(style, &[&base, &format!("meowcode-video-{}", unique_id())]);
    std::fs::create_dir_all(&directory).map_err(|error| error.to_string())?;
    let result = task(&directory);
    // 递归删除失败不能盖住真正的错误（Windows 上偶发文件占用）
    let _ = std::fs::remove_dir_all(&directory);
    result
}

fn unique_id() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos() as u64)
        .unwrap_or(0);
    let mixed = nanos
        ^ (COUNTER
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_mul(0x9e37_79b9_7f4a_7c15));
    format!(
        "{:08x}-{:04x}-4{:03x}-{:04x}-{:012x}",
        (mixed >> 32) as u32,
        (mixed >> 16) as u16,
        (mixed & 0xfff) as u16,
        ((mixed >> 48) as u16 & 0x3fff) | 0x8000,
        mixed & 0xffff_ffff_ffff
    )
}

fn read_image(file: &str) -> Option<Image> {
    let bytes = std::fs::read(file).ok()?;
    Some(Image {
        data: base64::engine::general_purpose::STANDARD.encode(bytes),
        mime_type: "image/jpeg".to_owned(),
    })
}

/// 9 帧联系表：单次 ffmpeg 调用完成 fps 采样 + 缩放 + 3×3 拼接。
pub fn grab_storyboard(
    file: &str,
    name: &str,
    start_option: Option<&str>,
    end_option: Option<&str>,
    runner: &dyn ProcessRunner,
) -> Result<VideoToolResult, String> {
    let meta = match probe(file, name, runner) {
        Ok(meta) => meta,
        Err(ProbeError::Output(output)) => return Ok(VideoToolResult::failure(output)),
        Err(ProbeError::Thrown(message)) => return Err(message),
    };

    let start = match start_option {
        Some(raw) if !raw.is_empty() => match parse_timestamp(raw) {
            Some(value) => value,
            None => {
                return Ok(VideoToolResult::failure(format!(
                    "Invalid start timestamp: {raw}"
                )));
            }
        },
        _ => 0.0,
    };
    let end = match end_option {
        Some(raw) if !raw.is_empty() => match parse_timestamp(raw) {
            Some(value) => value,
            None => {
                return Ok(VideoToolResult::failure(format!(
                    "Invalid end timestamp: {raw}"
                )));
            }
        },
        _ => meta.duration_seconds,
    };
    // `!(end > start)`：NaN 时也走「空区间」分支（JS 的比较对 NaN 全为 false）
    #[allow(clippy::neg_cmp_op_on_partial_ord)]
    if !(end > start) {
        return Ok(VideoToolResult::failure(format!(
            "Empty range: start {} is not before end {}.",
            format_timestamp(start),
            format_timestamp(end)
        )));
    }

    // `meta.durationSeconds || end`：0 被当作假值，区间退化成 [start, end)
    let duration_or_end = if meta.duration_seconds == 0.0 {
        end
    } else {
        meta.duration_seconds
    };
    let span = math_min(end, duration_or_end) - start;
    let rate = math_max(0.01, STORYBOARD_FRAMES as f64 / math_max(0.1, span));
    let tile_filter = format!(
        "fps={},scale={TILE_CELL_EDGE}:-1,tile=3x3",
        to_fixed(rate, 6)
    );

    with_temp_dir(|directory| {
        let out = crate::nodepath::join(
            crate::nodepath::PathStyle::native(),
            &[directory, "storyboard.jpg"],
        );
        let result = runner.run(
            &ffmpeg_path(),
            &[
                "-v".to_owned(),
                "error".to_owned(),
                "-y".to_owned(),
                "-ss".to_owned(),
                number_to_string(start),
                "-t".to_owned(),
                number_to_string(span),
                "-i".to_owned(),
                file.to_owned(),
                "-an".to_owned(),
                "-vf".to_owned(),
                tile_filter,
                "-frames:v".to_owned(),
                "1".to_owned(),
                "-q:v".to_owned(),
                "3".to_owned(),
                out.clone(),
            ],
        );
        let image = if result.status == Some(0) {
            read_image(&out)
        } else {
            None
        };
        let Some(image) = image else {
            return Ok(VideoToolResult::failure(format!(
                "ffmpeg could not render a storyboard: {}",
                trim_and_slice(&result.stderr, "no output file", 400)
            )));
        };

        let mut lines = vec![format!(
            "{} — 9 frames from {} to {}, one 3x3 contact sheet (reading order left→right, top→bottom).",
            describe_video_meta(name, &meta),
            format_timestamp(start),
            format_timestamp(start + span)
        )];
        for index in 0..STORYBOARD_FRAMES {
            // 采样点在每格中心：fps 采样落在 [start, start+span) 均匀分布
            let at = start + (span * (index as f64 + 0.5)) / STORYBOARD_FRAMES as f64;
            lines.push(format!("frame {} = {}", index + 1, format_timestamp(at)));
        }
        Ok(VideoToolResult {
            ok: true,
            output: lines.join("\n"),
            images: vec![image],
            meta: Some(meta),
        })
    })
}

/// 指定时间点取帧（≤4 帧，长边 2048）。
pub fn grab_frames(
    file: &str,
    name: &str,
    timestamps: &[String],
    runner: &dyn ProcessRunner,
) -> Result<VideoToolResult, String> {
    if timestamps.is_empty() {
        return Ok(VideoToolResult::failure(
            "frames mode requires a non-empty \"timestamps\" array.".to_owned(),
        ));
    }
    if timestamps.len() > MAX_FRAMES {
        return Ok(VideoToolResult::failure(format!(
            "At most {MAX_FRAMES} frames per call (got {}). Use mode=\"storyboard\" for a broad overview.",
            timestamps.len()
        )));
    }
    let mut seconds: Vec<f64> = Vec::with_capacity(timestamps.len());
    for raw in timestamps {
        match parse_timestamp(raw) {
            Some(value) => seconds.push(value),
            None => {
                return Ok(VideoToolResult::failure(format!(
                    "Invalid timestamp: {raw}"
                )));
            }
        }
    }

    let meta = match probe(file, name, runner) {
        Ok(meta) => meta,
        Err(ProbeError::Output(output)) => return Ok(VideoToolResult::failure(output)),
        Err(ProbeError::Thrown(message)) => return Err(message),
    };

    let beyond = seconds
        .iter()
        .find(|value| meta.duration_seconds > 0.0 && **value > meta.duration_seconds);
    if let Some(beyond) = beyond {
        return Ok(VideoToolResult::failure(format!(
            "Timestamp {} is past the end ({}).",
            format_timestamp(*beyond),
            format_timestamp(meta.duration_seconds)
        )));
    }

    with_temp_dir(|directory| {
        let style = crate::nodepath::PathStyle::native();
        let mut images: Vec<Image> = Vec::new();
        let mut lines = vec![format!(
            "{} — {} frame(s) at long edge {FRAME_EDGE}px.",
            describe_video_meta(name, &meta),
            seconds.len()
        )];
        for (index, second) in seconds.iter().enumerate() {
            let out =
                crate::nodepath::join(style, &[directory, &format!("frame-{}.jpg", index + 1)]);
            let result = runner.run(
                &ffmpeg_path(),
                &[
                    "-v".to_owned(),
                    "error".to_owned(),
                    "-y".to_owned(),
                    "-ss".to_owned(),
                    number_to_string(*second),
                    "-i".to_owned(),
                    file.to_owned(),
                    "-an".to_owned(),
                    "-vf".to_owned(),
                    format!("scale={FRAME_EDGE}:{FRAME_EDGE}:force_original_aspect_ratio=decrease"),
                    "-frames:v".to_owned(),
                    "1".to_owned(),
                    "-q:v".to_owned(),
                    "2".to_owned(),
                    out.clone(),
                ],
            );
            let image = if result.status == Some(0) {
                read_image(&out)
            } else {
                None
            };
            match image {
                None => lines.push(format!(
                    "frame {} = {} — FAILED: {}",
                    index + 1,
                    format_timestamp(*second),
                    trim_and_slice(&result.stderr, "no output", 200)
                )),
                Some(image) => {
                    images.push(image);
                    lines.push(format!(
                        "frame {} = {}",
                        index + 1,
                        format_timestamp(*second)
                    ));
                }
            }
        }
        if images.is_empty() {
            return Ok(VideoToolResult::failure(lines.join("\n")));
        }
        Ok(VideoToolResult {
            ok: true,
            output: lines.join("\n"),
            images,
            meta: Some(meta),
        })
    })
}

/// meta 模式：只读结构，0 图。
pub fn probe_video(
    file: &str,
    name: &str,
    runner: &dyn ProcessRunner,
) -> Result<VideoToolResult, String> {
    let meta = match probe(file, name, runner) {
        Ok(meta) => meta,
        Err(ProbeError::Output(output)) => return Ok(VideoToolResult::failure(output)),
        Err(ProbeError::Thrown(message)) => return Err(message),
    };
    Ok(VideoToolResult {
        ok: true,
        output: format!(
            "{}\nUse mode=\"storyboard\" for 9 evenly spaced frames, or mode=\"frames\" with up to 4 timestamps for detail.",
            describe_video_meta(name, &meta)
        ),
        images: Vec::new(),
        meta: Some(meta),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_timestamp_matches_node() {
        assert_eq!(parse_timestamp(""), None);
        assert_eq!(parse_timestamp("   "), None);
        assert_eq!(parse_timestamp("0"), Some(0.0));
        assert_eq!(parse_timestamp("90.5"), Some(90.5));
        assert_eq!(parse_timestamp("00:03.2"), Some(3.2));
        assert_eq!(parse_timestamp("1:20.5"), Some(80.5));
        assert_eq!(parse_timestamp("00:01:30"), Some(90.0));
        assert_eq!(parse_timestamp("1:2:3"), Some(3723.0));
        // Number("") 是 0：空段不是非法
        assert_eq!(parse_timestamp("1:"), Some(60.0));
        assert_eq!(parse_timestamp(":1"), Some(1.0));
        assert_eq!(parse_timestamp("12:60"), Some(780.0));
        assert_eq!(parse_timestamp("1.5:2"), Some(92.0));
        assert_eq!(parse_timestamp("1:2:3:4"), None);
        assert_eq!(parse_timestamp("1:-2"), None);
        assert_eq!(parse_timestamp("1e3"), None);
        assert_eq!(parse_timestamp(" 1 : 2 "), Some(62.0));
    }

    #[test]
    fn format_timestamp_matches_node() {
        assert_eq!(format_timestamp(0.0), "00:00.0");
        assert_eq!(format_timestamp(0.25), "00:00.3");
        assert_eq!(format_timestamp(59.95), "00:60.0");
        assert_eq!(format_timestamp(3600.0), "1:00:00.0");
        assert_eq!(format_timestamp(12345.678), "3:25:45.7");
        assert_eq!(format_timestamp(-5.0), "00:00.0");
    }

    #[test]
    fn parse_ffprobe_json_maps_fields() {
        let raw = r#"{"streams":[{"codec_type":"video","codec_name":"h264","width":1920,"height":1080,"avg_frame_rate":"30000/1001"},{"codec_type":"audio"}],"format":{"duration":"12.5"}}"#;
        let meta = parse_ffprobe_json(raw, 1234.0).unwrap().unwrap();
        assert_eq!(meta.duration_seconds, 12.5);
        assert_eq!(meta.width, json!(1920));
        assert_eq!(meta.fps, Some(29.97));
        assert!(meta.has_audio);
        assert_eq!(meta.bytes, 1234.0);
        assert_eq!(meta.video_codec, Some(json!("h264")));
    }

    #[test]
    fn parse_ffprobe_json_rejects_broken_payloads_like_node() {
        assert!(parse_ffprobe_json("null", 1.0).is_err());
        assert!(parse_ffprobe_json(r#"{"streams":{"codec_type":"video"}}"#, 1.0).is_err());
        assert!(
            parse_ffprobe_json(
                r#"{"streams":[{"codec_type":"video","avg_frame_rate":30}],"format":{}}"#,
                1.0
            )
            .is_err()
        );
        assert_eq!(parse_ffprobe_json("not json", 1.0).unwrap(), None);
    }

    #[test]
    fn format_bytes_matches_node() {
        assert_eq!(format_bytes(0.0), "1KB");
        assert_eq!(format_bytes(1023.0), "1KB");
        assert_eq!(format_bytes(1536.0), "2KB");
        assert_eq!(format_bytes(1024.0 * 1024.0 * 1.25), "1.3MB");
        assert_eq!(format_bytes(4.0 * 1024.0 * 1024.0 * 1024.0), "4.0GB");
    }
}
