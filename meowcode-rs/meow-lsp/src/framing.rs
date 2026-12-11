//! `Content-Length` 分帧（对齐 `src/lsp/framing.ts`）。
//!
//! 逐字节契约：头按 ASCII 解码（高位被掩掉）、`Content-Length` 必须落在行首、CRLF 与 LF
//! 两种分隔符共存时取「更靠前」的那个、body 不够长时原地等待、JSON 解析失败只报错不清缓冲。

use serde_json::Value;

use crate::js::to_node_json_string;

/// 头部超过这个字节数还没见到分隔符就判死（Node 的 `MAX_HEADER_BYTES`）。
pub const MAX_HEADER_BYTES: usize = 8 * 1024;
/// 单条消息 body 的上限（Node 的 `MAX_FRAME_BYTES`）。
pub const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;

/// 分帧错误的稳定分类：契约只对前三类做逐字比对，JSON 解析错误比对形状
/// （V8 的 `SyntaxError` 文案 Rust 复刻不了）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameErrorKind {
    HeaderTooLarge,
    MissingContentLength,
    InvalidContentLength,
    InvalidJson,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrameError {
    pub kind: FrameErrorKind,
    pub message: String,
}

impl FrameError {
    fn header_too_large() -> Self {
        Self {
            kind: FrameErrorKind::HeaderTooLarge,
            message: "LSP message header is too large.".to_owned(),
        }
    }

    fn missing_content_length() -> Self {
        Self {
            kind: FrameErrorKind::MissingContentLength,
            message: "LSP message is missing Content-Length.".to_owned(),
        }
    }

    fn invalid_content_length(digits: &str) -> Self {
        Self {
            kind: FrameErrorKind::InvalidContentLength,
            message: format!("Invalid LSP Content-Length: {digits}"),
        }
    }

    fn invalid_json(message: String) -> Self {
        Self {
            kind: FrameErrorKind::InvalidJson,
            message,
        }
    }
}

/// `encodeFrame`：头 + `\r\n\r\n` + JSON（长度按字节数算，不是字符数）。
pub fn encode_frame(message: &Value) -> Vec<u8> {
    let json = to_node_json_string(message);
    let body = json.as_bytes();
    let mut out = Vec::with_capacity(body.len() + 32);
    out.extend_from_slice(format!("Content-Length: {}\r\n\r\n", body.len()).as_bytes());
    out.extend_from_slice(body);
    out
}

/// `Buffer.toString("ascii")`：解码时把高位掩掉，所以 `é` 会变成 `i` 之类。
fn decode_ascii(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| (byte & 0x7f) as char).collect()
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// `/(?:^|\r?\n)Content-Length:\s*(\d+)/i` 的首次命中；返回捕获到的数字串。
fn match_content_length(header: &str) -> Option<String> {
    let chars: Vec<char> = header.chars().collect();
    let mut start = 0usize;
    while start <= chars.len() {
        // 正则从左到右试起点：`^` 只在 0 处成立，`\r?\n` 允许 `\r\n` 或单独 `\n`。
        let literal_start = if start == 0 {
            Some(0)
        } else if start >= chars.len() {
            None
        } else if chars[start] == '\n' {
            Some(start + 1)
        } else if chars[start] == '\r' && chars.get(start + 1) == Some(&'\n') {
            Some(start + 2)
        } else {
            None
        };
        if let Some(index) = literal_start {
            if let Some(digits) = try_content_length(&chars[index..]) {
                return Some(digits);
            }
        }
        start += 1;
    }
    None
}

fn try_content_length(rest: &[char]) -> Option<String> {
    const NAME: &[u8] = b"content-length:";
    if rest.len() < NAME.len() {
        return None;
    }
    for (offset, expected) in NAME.iter().enumerate() {
        let actual = rest[offset];
        if !actual.is_ascii() || (actual as u8).to_ascii_lowercase() != *expected {
            return None;
        }
    }
    let mut index = NAME.len();
    while index < rest.len() && is_ascii_space(rest[index]) {
        index += 1;
    }
    let digits_start = index;
    while index < rest.len() && rest[index].is_ascii_digit() {
        index += 1;
    }
    if index == digits_start {
        return None;
    }
    Some(rest[digits_start..index].iter().collect())
}

/// 头被 ASCII 解码过，`\s` 只可能落在 ASCII 空白上。
fn is_ascii_space(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\u{0B}' | '\u{0C}' | '\r')
}

/// `Number(digits)` + `Number.isInteger` + 上限检查。
fn parse_content_length(digits: &str) -> Option<usize> {
    let trimmed = digits.trim_start_matches('0');
    // 全零（哪怕几十位）就是 0；超出 u64 的数字串在 Node 里是 Infinity，直接判非法。
    if trimmed.is_empty() {
        return Some(0);
    }
    if trimmed.len() > 8 {
        return None;
    }
    let value: u64 = trimmed.parse().ok()?;
    if value > MAX_FRAME_BYTES as u64 {
        return None;
    }
    Some(value as usize)
}

/// 增量分帧器。
pub struct FrameParser {
    buffer: Vec<u8>,
    on_message: Box<dyn FnMut(Value) + Send>,
    on_error: Box<dyn FnMut(FrameError) + Send>,
}

impl FrameParser {
    pub fn new(
        on_message: impl FnMut(Value) + Send + 'static,
        on_error: impl FnMut(FrameError) + Send + 'static,
    ) -> Self {
        Self {
            buffer: Vec::new(),
            on_message: Box::new(on_message),
            on_error: Box::new(on_error),
        }
    }

    /// 喂一段字节；消息与错误按到达顺序同步回调。
    pub fn feed(&mut self, chunk: &[u8]) {
        self.buffer.extend_from_slice(chunk);
        loop {
            let crlf = find(&self.buffer, b"\r\n\r\n");
            let lf = find(&self.buffer, b"\n\n");
            let (header_end, separator_length) = match (crlf, lf) {
                (Some(crlf), lf) if lf.is_none_or(|lf| crlf <= lf) => (crlf, 4usize),
                (_, Some(lf)) => (lf, 2usize),
                _ => {
                    if self.buffer.len() > MAX_HEADER_BYTES {
                        (self.on_error)(FrameError::header_too_large());
                        self.buffer.clear();
                    }
                    return;
                }
            };

            if header_end > MAX_HEADER_BYTES {
                (self.on_error)(FrameError::header_too_large());
                self.buffer.clear();
                return;
            }

            let header = decode_ascii(&self.buffer[..header_end]);
            let Some(digits) = match_content_length(&header) else {
                // 头不合法只丢这一段，后面粘连的帧照常解析。
                (self.on_error)(FrameError::missing_content_length());
                self.buffer.drain(..header_end + separator_length);
                continue;
            };

            let Some(length) = parse_content_length(&digits) else {
                (self.on_error)(FrameError::invalid_content_length(&digits));
                self.buffer.clear();
                return;
            };

            let body_start = header_end + separator_length;
            if self.buffer.len() < body_start + length {
                return;
            }
            let body =
                String::from_utf8_lossy(&self.buffer[body_start..body_start + length]).into_owned();
            self.buffer.drain(..body_start + length);

            match serde_json::from_str::<Value>(&body) {
                Ok(mut message) => {
                    // JSON.parse 一律把数字读成 f64：超大整数要按同样口径归一。
                    crate::js::normalize_numbers(&mut message);
                    (self.on_message)(message);
                }
                Err(error) => (self.on_error)(FrameError::invalid_json(error.to_string())),
            }
        }
    }

    /// 当前残留缓冲（测试用：半包时应当原样保留）。
    pub fn buffered(&self) -> &[u8] {
        &self.buffer
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::{Arc, Mutex};

    type Sink<T> = Arc<Mutex<Vec<T>>>;

    fn collect() -> (FrameParser, Sink<Value>, Sink<FrameError>) {
        let messages = Arc::new(Mutex::new(Vec::new()));
        let errors = Arc::new(Mutex::new(Vec::new()));
        let message_sink = Arc::clone(&messages);
        let error_sink = Arc::clone(&errors);
        let parser = FrameParser::new(
            move |message| message_sink.lock().unwrap().push(message),
            move |error| error_sink.lock().unwrap().push(error),
        );
        (parser, messages, errors)
    }

    #[test]
    fn round_trips_one_message() {
        let (mut parser, messages, _) = collect();
        parser.feed(&encode_frame(
            &json!({ "jsonrpc": "2.0", "id": 1, "result": { "ok": true } }),
        ));
        assert_eq!(
            *messages.lock().unwrap(),
            vec![json!({ "jsonrpc": "2.0", "id": 1, "result": { "ok": true } })]
        );
    }

    #[test]
    fn splits_and_sticks_frames() {
        let (mut parser, messages, errors) = collect();
        let first = encode_frame(&json!({ "a": 1 }));
        let second = encode_frame(&json!({ "b": 2 }));
        let mut combined = first.clone();
        combined.extend_from_slice(&second);
        parser.feed(&combined[..5]);
        parser.feed(&combined[5..first.len() + 2]);
        parser.feed(&combined[first.len() + 2..]);
        assert_eq!(
            *messages.lock().unwrap(),
            vec![json!({ "a": 1 }), json!({ "b": 2 })]
        );
        assert!(errors.lock().unwrap().is_empty());
    }

    #[test]
    fn malformed_header_does_not_kill_the_parser() {
        let (mut parser, messages, errors) = collect();
        parser.feed(b"X-Nope: 1\r\n\r\n");
        parser.feed(&encode_frame(&json!({ "ok": true })));
        assert_eq!(errors.lock().unwrap().len(), 1);
        assert_eq!(*messages.lock().unwrap(), vec![json!({ "ok": true })]);
    }

    #[test]
    fn accepts_lf_only_separators() {
        let (mut parser, messages, _) = collect();
        let body = to_node_json_string(&json!({ "ok": true }));
        parser.feed(format!("Content-Length: {}\n\n{body}", body.len()).as_bytes());
        assert_eq!(*messages.lock().unwrap(), vec![json!({ "ok": true })]);
    }

    #[test]
    fn zero_length_body_reports_invalid_json() {
        let (mut parser, messages, errors) = collect();
        parser.feed(b"Content-Length: 0\r\n\r\n");
        assert!(messages.lock().unwrap().is_empty());
        assert_eq!(errors.lock().unwrap()[0].kind, FrameErrorKind::InvalidJson);
    }
}
