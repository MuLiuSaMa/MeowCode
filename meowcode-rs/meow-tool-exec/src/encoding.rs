//! 命令输出的解码（对齐 `src/agent/exec/encoding.ts`）。
//!
//! 原生工具在管道里按系统 OEM 码页写字节，而 PowerShell 的 cmdlet 输出已被 preamble
//! 固定成 UTF-8 —— 两者可能混在同一次输出里。所以解码顺序是：
//! 整体严格 UTF-8 → 剪掉采集截断留下的残尾再试 → 逐段按系统码页回退。
//! 「先剪残尾」这一步刻意放在整体失败之后：GBK 的末字节也可能落在 UTF-8 前导字节区间
//! （0xC2–0xF4），先剪会把一段合法的 GBK 砍掉。

use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use encoding_rs::Encoding;
use serde_json::{Map, Value};

/// chcp 码页 → WHATWG TextDecoder 标签；437 等无标签的码页宁可不回退也不猜。
fn legacy_label_for(code_page: u32) -> Option<&'static str> {
    match code_page {
        936 | 54936 => Some("gb18030"),
        950 => Some("big5"),
        932 => Some("shift_jis"),
        949 => Some("euc-kr"),
        866 => Some("ibm866"),
        _ => None,
    }
}

static LEGACY_LABEL: OnceLock<Mutex<Option<Option<String>>>> = OnceLock::new();

fn legacy_cache() -> &'static Mutex<Option<Option<String>>> {
    LEGACY_LABEL.get_or_init(|| Mutex::new(None))
}

/// 测试用：清掉探测缓存（探测结果在 Node 里也是进程级缓存）。
pub fn reset_legacy_output_label_for_tests() {
    *legacy_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
}

/// 测试用：把码页钉死成录制时的值。
///
/// 契约录像是中文 Windows（936 → gb18030）录的，CI 的 en-US runner 是 437/65001，
/// 同一段 GBK 字节会解出不同的字符。回放时按录像的码页解码，比的是解码逻辑本身，
/// 而不是跑测试的机器装了什么语言包。
pub fn set_legacy_output_label_for_tests(label: Option<&str>) {
    *legacy_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) =
        Some(label.map(std::string::ToString::to_string));
}

/// `getLegacyOutputLabel()`：非 Windows 直接 `undefined`。
pub fn get_legacy_output_label() -> Option<String> {
    if !cfg!(windows) {
        return None;
    }
    let mut guard = legacy_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if guard.is_none() {
        *guard = Some(probe_legacy_output_label());
    }
    guard.clone().flatten()
}

/// 探测一次 `chcp`；失败就维持 UTF-8 现状（探测本身也不能无限等：1s 硬上限）。
fn probe_legacy_output_label() -> Option<String> {
    let process = crate::env::process_env();
    let comspec = process
        .get("ComSpec")
        .and_then(Value::as_str)
        .unwrap_or("cmd.exe")
        .to_string();
    let mut command = Command::new(comspec);
    command
        .args(["/d", "/s", "/c", "chcp"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .env_clear()
        .envs(
            crate::env::command_env(&process)
                .iter()
                .map(|(k, v)| (k.clone(), v.as_str().unwrap_or_default().to_string())),
        );
    hide_window(&mut command);
    let mut child = command.spawn().ok()?;
    let mut stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        use std::io::Read;
        let mut buffer = Vec::new();
        let _ = stdout.read_to_end(&mut buffer);
        buffer
    });
    let deadline = Instant::now() + Duration::from_millis(1_000);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => break,
        }
    }
    let bytes = reader.join().unwrap_or_default();
    // chcp 文案随系统语言变化（Active code page / 活动代码页），只取第一段数字
    let text: String = bytes.iter().map(|byte| *byte as char).collect();
    let digits = first_digit_run(&text, 3, 5)?;
    let code_page: u32 = digits.parse().ok()?;
    legacy_label_for(code_page).map(str::to_string)
}

/// 第一个长度在 `[min, max]` 之间的连续数字串（等价 `/\\d{3,5}/` 的首个匹配）。
fn first_digit_run(text: &str, min: usize, max: usize) -> Option<&str> {
    let bytes = text.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if !bytes[index].is_ascii_digit() {
            index += 1;
            continue;
        }
        let start = index;
        while index < bytes.len() && bytes[index].is_ascii_digit() {
            index += 1;
        }
        let length = index - start;
        // 正则是贪婪 + 回溯：超长数字串会回退到 `max` 长度再试，仍不满足则整体不匹配。
        if length >= min {
            let take = length.min(max);
            return Some(&text[start..start + take]);
        }
    }
    None
}

#[cfg(windows)]
fn hide_window(command: &mut Command) {
    use std::os::windows::process::CommandExt;
    // CREATE_NO_WINDOW：探测进程不能弹控制台
    command.creation_flags(0x0800_0000);
}

#[cfg(not(windows))]
fn hide_window(_command: &mut Command) {}

/// 严格 UTF-8 解码；`TextDecoder` 默认会吃掉开头的 BOM（`ignoreBOM: false`）。
fn decode_utf8_fatal(bytes: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(bytes).ok()?;
    Some(match text.strip_prefix('\u{feff}') {
        Some(rest) => rest.to_string(),
        None => text.to_string(),
    })
}

/// 采集上限 / 超时可能把最后一个多字节字符截半；先剪掉残尾。
fn trim_incomplete_utf8_tail(buffer: &[u8]) -> &[u8] {
    let mut back = 1usize;
    while back <= 3.min(buffer.len()) {
        let byte = buffer[buffer.len() - back];
        if byte & 0xc0 == 0x80 {
            back += 1;
            continue;
        }
        if (0xc2..=0xf4).contains(&byte) {
            let need = if byte >= 0xf0 {
                4
            } else if byte >= 0xe0 {
                3
            } else {
                2
            };
            if back < need {
                return &buffer[..buffer.len() - back];
            }
        }
        break;
    }
    buffer
}

fn decode_output_segment(segment: &[u8], legacy: Option<&str>) -> String {
    if segment.is_empty() {
        return String::new();
    }
    if segment.iter().all(|byte| *byte <= 0x7f) {
        // `toString("latin1")`：纯 ASCII 时与 UTF-8 完全一致
        return segment.iter().map(|byte| *byte as char).collect();
    }
    if let Some(text) = decode_utf8_fatal(segment) {
        return text;
    }
    match legacy.and_then(|label| Encoding::for_label(label.as_bytes())) {
        Some(encoding) => encoding.decode(segment).0.into_owned(),
        None => String::from_utf8_lossy(segment).into_owned(),
    }
}

/// `decodeCommandOutput(buffer, legacyLabel)`
pub fn decode_command_output(buffer: &[u8], legacy_label: Option<&str>) -> String {
    if buffer.is_empty() {
        return String::new();
    }
    if let Some(text) = decode_utf8_fatal(buffer) {
        return text;
    }
    let trimmed = trim_incomplete_utf8_tail(buffer);
    if trimmed.len() != buffer.len() {
        if let Some(text) = decode_utf8_fatal(trimmed) {
            return text;
        }
    }
    let mut parts = String::new();
    let mut start = 0usize;
    for index in 0..=buffer.len() {
        let byte = if index == buffer.len() {
            None
        } else {
            Some(buffer[index])
        };
        if let Some(value) = byte {
            if value != 0x0a && value != 0x0d {
                continue;
            }
        }
        parts.push_str(&decode_output_segment(&buffer[start..index], legacy_label));
        if let Some(value) = byte {
            parts.push(if value == 0x0a { '\n' } else { '\r' });
        }
        start = index + 1;
    }
    parts
}

/// 采集上限 + ANSI 清理后的「头 + 滚动尾」管道（`createOutputSink` 的 Rust 形状）。
///
/// 直接复用 `meow_sandbox::capture::OutputSink`：执行器档比的就是原始字节，
/// 截断边界必须与沙箱 runner 完全同一份实现。
pub use meow_sandbox::capture::OutputSink;

/// `createOutputSink` 的便捷封装：带 ANSI 清理的推入。
pub struct CleanSink {
    stripper: meow_sandbox::capture::AnsiStripper,
    sink: OutputSink,
}

impl CleanSink {
    pub fn new(limit: usize) -> Self {
        Self {
            stripper: meow_sandbox::capture::AnsiStripper::new(),
            sink: OutputSink::new(limit),
        }
    }

    pub fn push(&mut self, chunk: &[u8]) {
        let cleaned = self.stripper.push(chunk);
        if !cleaned.is_empty() {
            self.sink.push(&cleaned);
        }
    }

    pub fn flush(&mut self) {
        let tail = self.stripper.flush();
        if !tail.is_empty() {
            self.sink.push(&tail);
        }
    }

    pub fn buffer(&self) -> Vec<u8> {
        self.sink.buffer()
    }

    pub fn tail(&self) -> Vec<u8> {
        self.sink.tail()
    }

    pub fn omitted_bytes(&self) -> usize {
        self.sink.omitted_bytes()
    }

    pub fn capped(&self) -> bool {
        self.sink.capped()
    }
}

/// 拼一个空的 env（给只用 `commandEnv` 的调用点）。
pub fn empty_env() -> Map<String, Value> {
    Map::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pure_ascii_decodes_verbatim() {
        assert_eq!(decode_command_output(b"hello\n", None), "hello\n");
        assert_eq!(decode_command_output(b"", None), "");
    }

    #[test]
    fn utf8_with_bom_drops_the_bom_like_textdecoder() {
        assert_eq!(decode_command_output(&[0xef, 0xbb, 0xbf, b'a'], None), "a");
    }

    #[test]
    fn gbk_bytes_fall_back_to_the_legacy_code_page() {
        assert_eq!(decode_command_output(&[0xd6, 0xd0], Some("gb18030")), "中");
    }

    #[test]
    fn mixed_segments_keep_line_breaks() {
        // 一段 UTF-8 + 一段 GBK，用 \n 分开：逐段回退后换行必须原样留下
        let bytes = [0xe4, 0xb8, 0xad, b'\n', 0xd6, 0xd0];
        assert_eq!(decode_command_output(&bytes, Some("gb18030")), "中\n中");
    }

    #[test]
    fn incomplete_utf8_tail_is_trimmed_before_giving_up() {
        // 「中」的 UTF-8 少了最后一字节：整体解不通，剪掉残尾后能解出剩下的内容
        let mut bytes = "中".as_bytes().to_vec();
        bytes.push(0xe4);
        bytes.push(0xb8);
        assert_eq!(decode_command_output(&bytes, None), "中");
    }

    #[test]
    fn digit_run_respects_the_length_window() {
        assert_eq!(first_digit_run("Active code page: 936", 3, 5), Some("936"));
        assert_eq!(first_digit_run("12", 3, 5), None);
        assert_eq!(first_digit_run("1234567", 3, 5), Some("12345"));
    }
}
