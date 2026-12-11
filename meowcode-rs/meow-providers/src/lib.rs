//! meow-providers：模型协议的入站解析。
//!
//! 阶段 2 的第一刀只做 **replay**：给定一段 SSE 分块字节，产出与 Node 端 streamer 相同的
//! 结果。这里刻意不含网络层——`reqwest` / `eventsource-stream` 等真正发请求的部分晚些再加，
//! 这样「解析是否与 Node 一致」可以完全离线对着录制验证。
//!
//! 覆盖的协议见各模块；`anthropic-messages` 与 `openai-responses` 还没接。

pub mod anthropic_messages;
pub mod anthropic_outbound;
pub mod anthropic_tools;
pub mod cache_plan;
pub mod chat_completions;
pub mod model_request;
pub mod net;
pub mod responses;

use meow_store::js::trim_js;
use serde_json::Value;

/// `new URL(url).hostname.toLowerCase()`；解析不了返回空串。
pub(crate) fn hostname_of(url: &str) -> String {
    let Some(after_scheme) = url.split_once("://").map(|(_, rest)| rest) else {
        return String::new();
    };
    let authority = after_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default();
    let host = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    // IPv6 字面量：`[::1]:8080`
    let host = if let Some(rest) = host.strip_prefix('[') {
        rest.split_once(']').map_or(host, |(inside, _)| inside)
    } else {
        host.split(':').next().unwrap_or(host)
    };
    host.to_lowercase()
}

/// replay 的失败原因，与 Node 端 streamer 抛出的两类错误对应。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReplayError {
    /// 流里出现 `error.message`：Node 端 `throw new Error(chunk.error.message)`。
    Provider(String),
    /// 既没收到 `[DONE]` 也没有 `finish_reason`：Node 端认为响应不完整。
    Incomplete,
}

/// SSE 流里的一帧。三个协议共用同一套 `readSseFrames` 语义。
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Frame {
    /// `data: [DONE]`：`readSseFrames` 收到它就 cancel 并 return，后面的行不再处理。
    Done,
    /// 一帧解析成功的 JSON。
    Json(Value),
}

/// 把 SSE 分块解码成帧。`[DONE]` 之后的内容直接丢掉。
///
/// 非 `data:` 行与解析失败的行不产出帧（Node 端 `parseJson` 失败当没有这一帧，不是错误）。
/// 分块边界对结果没有影响：Node 用 `TextDecoder({stream:true})` 增量解码，这里把字节拼起来
/// 一次解码——多字节字符被边界切开时两者结果相同。
pub(crate) fn frames(chunks: &[Vec<u8>]) -> Vec<Frame> {
    let mut bytes: Vec<u8> = Vec::new();
    for chunk in chunks {
        bytes.extend_from_slice(chunk);
    }
    let text = String::from_utf8_lossy(&bytes);
    let mut out = Vec::new();
    for line in text
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
    {
        let trimmed = trim_js(line);
        if !trimmed.starts_with("data:") {
            continue;
        }
        let data = trim_js(&trimmed["data:".len()..]);
        if data == "[DONE]" {
            out.push(Frame::Done);
            return out;
        }
        if let Ok(parsed) = serde_json::from_str::<Value>(data) {
            out.push(Frame::Json(parsed));
        }
    }
    out
}

/// JS 的 `?.` + 真值判断：`null` / 缺省 / 空串都当「没有」。
pub(crate) fn truthy_str(value: Option<&Value>) -> Option<&str> {
    value
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
}

/// JS 的真值判断：`0` / `""` / `null` / `false` / 缺省都是假。
pub(crate) fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(number)) => number.as_f64().is_some_and(|n| n != 0.0 && !n.is_nan()),
        Some(Value::String(text)) => !text.is_empty(),
        Some(_) => true,
    }
}

/// JS 的 `??` 链上的一环：数字或 `null`/缺省（`null` 也往下走）。
pub(crate) fn number(value: Option<&Value>) -> Option<f64> {
    value.and_then(Value::as_f64)
}

/// 按 `??` 顺序取第一个非 null 的数字。
pub(crate) fn coalesce(chain: &[Option<f64>]) -> Option<f64> {
    chain.iter().copied().flatten().next()
}
