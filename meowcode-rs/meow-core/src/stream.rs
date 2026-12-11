//! 流式桥：provider 的 SSE 字节流 → 回合循环认识的 [`StreamChunk`] 序列。
//!
//! `meow-providers` 的 replay 只回答「这段流最终是什么」；回合循环在流**进行中**还要思考 /
//! 正文增量（落事件与半截检查点）、工具调用进度与参数闭合（流中提前执行只读工具）、实时用量、
//! 结束原因与错误。这里按三个协议 streamer 的真实回调点产出同样的顺序，最终结果仍交给
//! [`meow_providers::net::replay_for`]——chunk 是增量视图，不是第二套解析。
//!
//! # 三种协议的差异（归一之前先按协议各自解析）
//!
//! | 语义 | chat-completions | anthropic-messages | openai-responses |
//! | --- | --- | --- | --- |
//! | 思考 | `delta.reasoning_content ?? delta.reasoning` | `content_block_delta.thinking_delta` | `response.reasoning_summary_text.delta` |
//! | 正文 | `delta.content` | `content_block_delta.text_delta` | `response.output_text.delta` |
//! | 工具槽位 | `tool_calls[].index` | content block `index` | `call_id ?? item.id` |
//! | 参数 | `function.arguments` 增量 | `input_json_delta.partial_json` 增量 | `function_call_arguments.delta` 增量；`output_item.done` 整段替换 |
//! | 用量口径 | `prompt` 含缓存，夹取 cached/write | `input` 不含缓存，总输入 = input + read + write | `input` 含缓存，uncached = input - cached - write |
//! | 结束 | `[DONE]` 或 `finish_reason` | `message_stop` 或 `[DONE]` | `response.completed` / `response.incomplete` |
//!
//! 进度采样（`count` / `names` / `path` / `chars` 与 512 字符闸）与 Node 的
//! `createToolProgressSampler` 同口径；参数闭合用 `isToolCallComplete` 的三重校验
//! （id、name、参数整体可 `JSON.parse`）。chat-completions 在流结束时会强制补一条最终进度，
//! anthropic / responses 不会——这个差异也保留。

use meow_protocol::{StreamOutcome, TokenUsage, ToolCall, ToolCallFunction};
use meow_providers::ReplayError;
use meow_providers::net::{
    ByteStream, CancelToken, NetError, Protocol, SseOptions, read_sse_frames, replay_for,
};
use serde_json::{Map, Value};

/// 流式增量：顺序 = 帧到达顺序 = Node streamer 的回调顺序。
#[derive(Debug, Clone, PartialEq)]
pub enum StreamChunk {
    /// 思考增量（`onThinking`）。
    Thinking { delta: String },
    /// 正文增量（`onDelta`）。
    Text { delta: String },
    /// 工具调用进度摘要（`onToolCall`）：已经按 provider 的 512 字符闸节流。
    ToolProgress(ToolCallProgress),
    /// 参数已完整闭合（`onToolCallComplete`）：可以提前执行只读工具。
    ToolCallComplete { call: ToolCall },
    /// 实时用量快照（`onUsage`）；同一份用量不会重复发。
    Usage { usage: TokenUsage },
    /// 流正常结束；`reason` 与最终 `StreamOutcome::finish_reason` 相同。
    Finished { reason: Option<String> },
}

impl StreamChunk {
    /// 契约用的 JSON 形状。键序固定，`fixtures/stream/` 逐字节比对。
    pub fn to_json(&self) -> Value {
        match self {
            Self::Thinking { delta } => {
                let mut map = Map::new();
                map.insert("type".to_owned(), Value::from("thinking"));
                map.insert("delta".to_owned(), Value::from(delta.as_str()));
                Value::Object(map)
            }
            Self::Text { delta } => {
                let mut map = Map::new();
                map.insert("type".to_owned(), Value::from("text"));
                map.insert("delta".to_owned(), Value::from(delta.as_str()));
                Value::Object(map)
            }
            Self::ToolProgress(progress) => progress.to_json(),
            Self::ToolCallComplete { call } => {
                let mut map = Map::new();
                map.insert("type".to_owned(), Value::from("tool_call_complete"));
                map.insert(
                    "call".to_owned(),
                    serde_json::to_value(call).unwrap_or(Value::Null),
                );
                Value::Object(map)
            }
            Self::Usage { usage } => {
                let mut map = Map::new();
                map.insert("type".to_owned(), Value::from("usage"));
                map.insert(
                    "usage".to_owned(),
                    serde_json::to_value(usage).unwrap_or(Value::Null),
                );
                Value::Object(map)
            }
            Self::Finished { reason } => {
                let mut map = Map::new();
                map.insert("type".to_owned(), Value::from("finished"));
                if let Some(reason) = reason {
                    map.insert("reason".to_owned(), Value::from(reason.as_str()));
                }
                Value::Object(map)
            }
        }
    }
}

/// `ToolCallProgress`：与 Node 的 `summarizeToolCalls` 同形（不落盘，只进事件）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCallProgress {
    pub count: usize,
    pub tool: Option<String>,
    pub names: Option<Vec<String>>,
    pub path: Option<String>,
    /// 已到达的参数长度（UTF-16 码元，与 JS 的 `.length` 一致）
    pub chars: usize,
}

impl ToolCallProgress {
    fn to_json(&self) -> Value {
        let mut map = Map::new();
        map.insert("type".to_owned(), Value::from("tool_progress"));
        map.insert("count".to_owned(), Value::from(self.count));
        if let Some(tool) = &self.tool {
            map.insert("tool".to_owned(), Value::from(tool.as_str()));
        }
        if let Some(names) = &self.names {
            map.insert(
                "names".to_owned(),
                Value::Array(
                    names
                        .iter()
                        .map(|name| Value::from(name.as_str()))
                        .collect(),
                ),
            );
        }
        if let Some(path) = &self.path {
            map.insert("path".to_owned(), Value::from(path.as_str()));
        }
        map.insert("chars".to_owned(), Value::from(self.chars));
        Value::Object(map)
    }
}

/// 读流所需的上下文。
pub struct StreamOptions<'a> {
    pub protocol: Protocol,
    /// `openai-responses` 的增量链是否生效（决定最终结果是否回传 `response_id`）。
    pub incremental_active: bool,
    pub sse: SseOptions,
    pub cancel: Option<&'a CancelToken>,
    /// Node 的 `Date.now()`。anthropic 的实时用量按 32 token + 250ms 节流；
    /// 契约回放用常数时钟，帧之间没有时间流逝。
    pub now_ms: &'a dyn Fn() -> f64,
}

impl<'a> StreamOptions<'a> {
    pub fn new(protocol: Protocol, now_ms: &'a dyn Fn() -> f64) -> Self {
        Self {
            protocol,
            incremental_active: false,
            sse: SseOptions::default(),
            cancel: None,
            now_ms,
        }
    }
}

/// 「读 SSE 帧 → 增量 chunk → 最终结果」。
///
/// 错误顺序与 Node 一致：帧里的 `error.message` / `response.failed` 立刻让这条流失败；
/// 流结束但没有终态帧时是 [`ReplayError::Incomplete`]。最终结果统一走
/// [`meow_providers::net::replay_for`]，所以增量视图与 `meow-providers` 的 replay 不会漂移。
pub async fn read_stream(
    body: ByteStream,
    options: &StreamOptions<'_>,
    on_chunk: &mut dyn FnMut(StreamChunk),
) -> Result<StreamOutcome, NetError> {
    let mut decoder = StreamDecoder::new(options.protocol);
    let mut produced = Vec::new();
    let read = read_sse_frames(
        body,
        &mut |data| {
            produced.clear();
            let progress = decoder.on_frame(data, (options.now_ms)(), &mut produced);
            for chunk in produced.drain(..) {
                on_chunk(chunk);
            }
            progress
        },
        &options.sse,
        options.cancel,
    )
    .await?;

    // 即使 finish 报错也要把已经产出的尾部 chunk 发出去：Node 在 throw 之前已经回调过它们
    // （chat-completions 的最终进度就落在完整性检查之前）。
    let mut tail = Vec::new();
    let finished = decoder.finish((options.now_ms)(), &mut tail);
    for chunk in tail {
        on_chunk(chunk);
    }
    finished.map_err(NetError::Replay)?;

    replay_for(options.protocol, &read.chunks, options.incremental_active).map_err(NetError::Replay)
}

/// 增量状态机：一个协议一个实现，产出顺序对齐各自的 Node streamer。
pub struct StreamDecoder {
    protocol: Protocol,
    state: State,
    error: Option<ReplayError>,
}

enum State {
    Chat(ChatState),
    Anthropic(AnthropicState),
    Responses(ResponsesState),
}

impl StreamDecoder {
    pub fn new(protocol: Protocol) -> Self {
        let state = match protocol {
            Protocol::ChatCompletions => State::Chat(ChatState::default()),
            Protocol::AnthropicMessages => State::Anthropic(AnthropicState::default()),
            Protocol::OpenAiResponses => State::Responses(ResponsesState::default()),
        };
        Self {
            protocol,
            state,
            error: None,
        }
    }

    pub fn protocol(&self) -> Protocol {
        self.protocol
    }

    /// 处理一帧 `data:` 载荷。返回值 = 这一帧有没有新的内容（`read_sse_frames` 的超时口径）。
    ///
    /// 帧内错误会让后续帧全部被忽略（Node 在回调里直接 throw），错误在 [`Self::finish`]
    /// 时返回。
    pub fn on_frame(&mut self, data: &str, now_ms: f64, out: &mut Vec<StreamChunk>) -> bool {
        if self.error.is_some() {
            return false;
        }
        let result = match &mut self.state {
            State::Chat(state) => state.on_frame(data, out),
            State::Anthropic(state) => state.on_frame(data, now_ms, out),
            State::Responses(state) => state.on_frame(data, out),
        };
        match result {
            Ok(progress) => progress,
            Err(error) => {
                self.error = Some(error);
                false
            }
        }
    }

    /// 流结束：补协议特有的尾块（chat 的强制进度 / anthropic 的最终用量）并检查完整性。
    pub fn finish(&mut self, now_ms: f64, out: &mut Vec<StreamChunk>) -> Result<(), ReplayError> {
        if let Some(error) = &self.error {
            return Err(error.clone());
        }
        match &mut self.state {
            State::Chat(state) => state.finish(out),
            State::Anthropic(state) => state.finish(now_ms, out),
            State::Responses(state) => state.finish(out),
        }
    }
}

// ---------------------------------------------------------------------------
// 共用：调用累积 / 进度采样 / 参数闭合判定
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
struct CallState {
    id: String,
    name: String,
    arguments: String,
}

impl CallState {
    /// `isToolCallComplete`：id、name 都到，参数非空且整体可解析。
    fn complete(&self) -> bool {
        !self.id.is_empty()
            && !self.name.is_empty()
            && !self.arguments.trim().is_empty()
            && serde_json::from_str::<Value>(&self.arguments).is_ok()
    }

    fn snapshot(&self) -> ToolCall {
        ToolCall {
            id: self.id.clone(),
            kind: "function".to_owned(),
            function: ToolCallFunction {
                name: self.name.clone(),
                arguments: self.arguments.clone(),
            },
        }
    }
}

#[derive(Debug, Default)]
struct ProgressSampler {
    last_key: String,
    last_chars: usize,
}

impl ProgressSampler {
    fn sample(&mut self, calls: &[&CallState], force: bool) -> Option<ToolCallProgress> {
        let chars: usize = calls
            .iter()
            .map(|call| call.arguments.encode_utf16().count())
            .sum();
        let key = format!(
            "{}|{}",
            calls.len(),
            calls
                .last()
                .map(|call| call.name.as_str())
                .unwrap_or_default()
        );
        if !force
            && !self.last_key.is_empty()
            && key == self.last_key
            && chars.saturating_sub(self.last_chars) < 512
        {
            return None;
        }
        self.last_key = key;
        self.last_chars = chars;

        let names: Vec<String> = calls
            .iter()
            .map(|call| call.name.clone())
            .filter(|name| !name.is_empty())
            .collect();
        let path = calls.iter().find_map(|call| partial_path(&call.arguments));
        Some(ToolCallProgress {
            count: calls.len(),
            tool: names.last().cloned(),
            names: if names.is_empty() { None } else { Some(names) },
            path,
            chars,
        })
    }
}

fn sample_of(
    sampler: &mut ProgressSampler,
    calls: &[(i64, CallState)],
    force: bool,
) -> Option<ToolCallProgress> {
    let values: Vec<&CallState> = calls.iter().map(|(_, call)| call).collect();
    sampler.sample(&values, force)
}

/// `readPartialPath`：从**可能还没流完**的 JSON 参数里读出 `path` / `file_path`。
///
/// 只接受已闭合的字符串（避免显示半截文件名）；取正则能匹配到的最靠前的一处。
fn partial_path(arguments: &str) -> Option<String> {
    let mut best: Option<(usize, String)> = None;
    for key in ["\"path\"", "\"file_path\""] {
        let mut from = 0;
        while let Some(offset) = arguments[from..].find(key) {
            let start = from + offset;
            if let Some(value) = path_value_at(arguments, start + key.len()) {
                if best
                    .as_ref()
                    .is_none_or(|(best_start, _)| start < *best_start)
                {
                    best = Some((start, value));
                }
                break;
            }
            from = start + key.len();
        }
    }
    best.map(|(_, value)| value)
}

/// 从键名之后读 `\s*:\s*"…"`，用 `serde_json` 解转义（与 Node 的 `JSON.parse` 同语义）。
fn path_value_at(arguments: &str, mut index: usize) -> Option<String> {
    let bytes = arguments.as_bytes();
    while index < bytes.len() && bytes[index].is_ascii_whitespace() {
        index += 1;
    }
    if bytes.get(index) != Some(&b':') {
        return None;
    }
    index += 1;
    while index < bytes.len() && bytes[index].is_ascii_whitespace() {
        index += 1;
    }
    if bytes.get(index) != Some(&b'"') {
        return None;
    }
    let start = index;
    index += 1;
    while index < bytes.len() {
        match bytes[index] {
            b'\\' => index += 2,
            b'"' => {
                let value = serde_json::from_str::<String>(&arguments[start..=index]).ok()?;
                return (!value.trim().is_empty()).then_some(value);
            }
            _ => index += 1,
        }
    }
    None
}

fn text(value: Option<&Value>) -> Option<&str> {
    value
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
}

fn number(value: Option<&Value>) -> Option<f64> {
    value.and_then(Value::as_f64)
}

/// JS 真值：`0` / `""` / `null` / `false` / 缺省都是假。
fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(number)) => number.as_f64().is_some_and(|value| value != 0.0),
        Some(Value::String(text)) => !text.is_empty(),
        Some(_) => true,
    }
}

fn count(value: Option<f64>) -> Option<u32> {
    value.map(|value| value.max(0.0) as u32)
}

fn parse(data: &str) -> Option<Value> {
    serde_json::from_str(data).ok()
}

fn error_message(value: &Value) -> Option<&str> {
    text(value.get("error").and_then(|error| error.get("message")))
}

// ---------------------------------------------------------------------------
// chat-completions
// ---------------------------------------------------------------------------

#[derive(Default)]
struct ChatState {
    calls: Vec<(i64, CallState)>,
    completed: Vec<i64>,
    sampler: ProgressSampler,
    reported_usage: Option<TokenUsage>,
    finish_reason: Option<String>,
    saw_done: bool,
}

impl ChatState {
    fn on_frame(&mut self, data: &str, out: &mut Vec<StreamChunk>) -> Result<bool, ReplayError> {
        if data == "[DONE]" {
            self.saw_done = true;
            return Ok(false);
        }
        let Some(parsed) = parse(data) else {
            return Ok(false);
        };
        if let Some(message) = error_message(&parsed) {
            return Err(ReplayError::Provider(message.to_owned()));
        }
        // 用量先于 choices：同一帧里 onUsage 在 onDelta 之前
        if let Some(raw) = parsed.get("usage").filter(|usage| truthy(Some(usage))) {
            let usage = meow_providers::chat_completions::derive_usage(raw);
            if self.reported_usage.as_ref() != Some(&usage) {
                self.reported_usage = Some(usage.clone());
                out.push(StreamChunk::Usage { usage });
            }
        }

        let Some(choice) = parsed
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|choices| choices.first())
        else {
            return Ok(false);
        };
        if let Some(reason) = text(choice.get("finish_reason")) {
            self.finish_reason = Some(reason.to_owned());
        }
        let Some(delta) = choice.get("delta") else {
            return Ok(false);
        };
        let mut progressed = false;

        if let Some(thinking) =
            text(delta.get("reasoning_content")).or_else(|| text(delta.get("reasoning")))
        {
            out.push(StreamChunk::Thinking {
                delta: thinking.to_owned(),
            });
            progressed = true;
        }
        if let Some(content) = text(delta.get("content")) {
            out.push(StreamChunk::Text {
                delta: content.to_owned(),
            });
            progressed = true;
        }
        let Some(partials) = delta.get("tool_calls").and_then(Value::as_array) else {
            return Ok(progressed);
        };
        for partial in partials {
            let index = number(partial.get("index")).unwrap_or(0.0) as i64;
            let position = match self.calls.iter().position(|(key, _)| *key == index) {
                Some(position) => position,
                None => {
                    self.calls.push((index, CallState::default()));
                    self.calls.len() - 1
                }
            };
            {
                let call = &mut self.calls[position].1;
                if let Some(id) = text(partial.get("id")) {
                    call.id = id.to_owned();
                }
                let function = partial.get("function");
                if let Some(name) = text(function.and_then(|function| function.get("name"))) {
                    call.name = name.to_owned();
                }
                if let Some(arguments) =
                    text(function.and_then(|function| function.get("arguments")))
                {
                    call.arguments.push_str(arguments);
                    progressed = true;
                }
            }
            if let Some(progress) = sample_of(&mut self.sampler, &self.calls, false) {
                out.push(StreamChunk::ToolProgress(progress));
            }
            if !self.completed.contains(&index) && self.calls[position].1.complete() {
                self.completed.push(index);
                out.push(StreamChunk::ToolCallComplete {
                    call: self.calls[position].1.snapshot(),
                });
            }
        }
        Ok(progressed)
    }

    fn finish(&mut self, out: &mut Vec<StreamChunk>) -> Result<(), ReplayError> {
        // 流结束强制补一次：末段参数可能没跨过 512 字符窗口
        if !self.calls.is_empty() {
            if let Some(progress) = sample_of(&mut self.sampler, &self.calls, true) {
                out.push(StreamChunk::ToolProgress(progress));
            }
        }
        if !self.saw_done && self.finish_reason.is_none() {
            return Err(ReplayError::Incomplete);
        }
        out.push(StreamChunk::Finished {
            reason: self.finish_reason.clone(),
        });
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// anthropic-messages
// ---------------------------------------------------------------------------

#[derive(Default)]
struct AnthropicState {
    calls: Vec<(i64, CallState)>,
    completed: Vec<i64>,
    sampler: ProgressSampler,
    input_tokens: Option<f64>,
    output_tokens: Option<f64>,
    cached_input_tokens: Option<f64>,
    cache_creation_tokens: Option<f64>,
    reported_usage: Option<TokenUsage>,
    last_usage_at: f64,
    finish_reason: Option<String>,
    saw_terminal: bool,
}

impl AnthropicState {
    fn on_frame(
        &mut self,
        data: &str,
        now_ms: f64,
        out: &mut Vec<StreamChunk>,
    ) -> Result<bool, ReplayError> {
        if data == "[DONE]" {
            self.saw_terminal = true;
            return Ok(false);
        }
        let Some(parsed) = parse(data) else {
            return Ok(false);
        };
        if let Some(message) = error_message(&parsed) {
            return Err(ReplayError::Provider(message.to_owned()));
        }
        let kind = parsed.get("type").and_then(Value::as_str).unwrap_or("");
        if kind == "message_stop" {
            self.saw_terminal = true;
        }

        // message_start / message_delta 都可能带用量；输入与缓存用 max 合并
        self.apply_usage(
            parsed
                .get("message")
                .and_then(|message| message.get("usage")),
        );
        self.apply_usage(parsed.get("usage"));
        self.emit_usage(now_ms, false, out);

        if kind == "message_delta" {
            if let Some(stop) = text(
                parsed
                    .get("delta")
                    .and_then(|delta| delta.get("stop_reason")),
            ) {
                self.finish_reason = Some(
                    match stop {
                        "max_tokens" => "length",
                        "tool_use" => "tool_calls",
                        _ => "stop",
                    }
                    .to_owned(),
                );
            }
        }

        if kind == "content_block_start" {
            let index = number(parsed.get("index")).unwrap_or(0.0) as i64;
            let block = parsed.get("content_block");
            match block
                .and_then(|block| block.get("type"))
                .and_then(Value::as_str)
            {
                // thinking / redacted_thinking 只进最终结果，不产生 chunk
                Some("thinking") | Some("redacted_thinking") => {}
                Some("tool_use") => {
                    let call = CallState {
                        id: block
                            .and_then(|block| block.get("id"))
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned(),
                        name: block
                            .and_then(|block| block.get("name"))
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned(),
                        arguments: String::new(),
                    };
                    match self.calls.iter().position(|(key, _)| *key == index) {
                        Some(position) => self.calls[position].1 = call,
                        None => self.calls.push((index, call)),
                    }
                    if let Some(progress) = sample_of(&mut self.sampler, &self.calls, false) {
                        out.push(StreamChunk::ToolProgress(progress));
                    }
                }
                _ => {}
            }
            return Ok(false);
        }

        if kind != "content_block_delta" {
            return Ok(false);
        }
        let index = number(parsed.get("index")).unwrap_or(0.0) as i64;
        let delta = parsed.get("delta");
        let delta_type = delta
            .and_then(|delta| delta.get("type"))
            .and_then(Value::as_str);
        match delta_type {
            Some("thinking_delta") => {
                let Some(thinking) = text(delta.and_then(|delta| delta.get("thinking"))) else {
                    return Ok(false);
                };
                out.push(StreamChunk::Thinking {
                    delta: thinking.to_owned(),
                });
                Ok(true)
            }
            Some("text_delta") => {
                let Some(content) = text(delta.and_then(|delta| delta.get("text"))) else {
                    return Ok(false);
                };
                out.push(StreamChunk::Text {
                    delta: content.to_owned(),
                });
                Ok(true)
            }
            Some("input_json_delta") => {
                let Some(partial) = text(delta.and_then(|delta| delta.get("partial_json"))) else {
                    return Ok(false);
                };
                let Some(position) = self.calls.iter().position(|(key, _)| *key == index) else {
                    return Ok(false);
                };
                self.calls[position].1.arguments.push_str(partial);
                if let Some(progress) = sample_of(&mut self.sampler, &self.calls, false) {
                    out.push(StreamChunk::ToolProgress(progress));
                }
                if !self.completed.contains(&index) && self.calls[position].1.complete() {
                    self.completed.push(index);
                    out.push(StreamChunk::ToolCallComplete {
                        call: self.calls[position].1.snapshot(),
                    });
                }
                Ok(true)
            }
            // signature_delta 只补思考块的签名，不进 chunk
            _ => Ok(false),
        }
    }

    fn apply_usage(&mut self, usage: Option<&Value>) {
        let Some(usage) = usage else {
            return;
        };
        if let Some(value) = number(usage.get("input_tokens")) {
            self.input_tokens = Some(self.input_tokens.unwrap_or(0.0).max(value));
        }
        if let Some(value) = number(usage.get("output_tokens")) {
            self.output_tokens = Some(value);
        }
        if let Some(value) = number(usage.get("cache_read_input_tokens")) {
            self.cached_input_tokens = Some(self.cached_input_tokens.unwrap_or(0.0).max(value));
        }
        if let Some(value) = number(usage.get("cache_creation_input_tokens")) {
            self.cache_creation_tokens = Some(self.cache_creation_tokens.unwrap_or(0.0).max(value));
        }
    }

    /// 对外统一的用量形状：Anthropic 的 `input_tokens` 不含缓存部分。
    fn build_usage(&self) -> Option<TokenUsage> {
        let has_usage = self.input_tokens.is_some()
            || self.cached_input_tokens.is_some()
            || self.cache_creation_tokens.is_some();
        if !has_usage {
            return None;
        }
        Some(TokenUsage {
            input_tokens: count(Some(
                self.input_tokens.unwrap_or(0.0)
                    + self.cached_input_tokens.unwrap_or(0.0)
                    + self.cache_creation_tokens.unwrap_or(0.0),
            )),
            uncached_input_tokens: count(self.input_tokens),
            output_tokens: count(self.output_tokens),
            cache_read_tokens: count(self.cached_input_tokens),
            cache_write_tokens: count(self.cache_creation_tokens),
        })
    }

    /// 输入 / 缓存一到就发；纯输出增长按 32 token + 250ms 节流。
    fn emit_usage(&mut self, now_ms: f64, force: bool, out: &mut Vec<StreamChunk>) {
        let Some(next) = self.build_usage() else {
            return;
        };
        let metadata_changed = match &self.reported_usage {
            None => true,
            Some(previous) => {
                previous.input_tokens != next.input_tokens
                    || previous.cache_read_tokens != next.cache_read_tokens
                    || previous.cache_write_tokens != next.cache_write_tokens
            }
        };
        let output_grew = f64::from(next.output_tokens.unwrap_or(0))
            - f64::from(
                self.reported_usage
                    .as_ref()
                    .and_then(|usage| usage.output_tokens)
                    .unwrap_or(0),
            );
        if !force
            && !metadata_changed
            && !(output_grew >= 32.0 && now_ms - self.last_usage_at >= 250.0)
        {
            return;
        }
        if force && !metadata_changed && output_grew <= 0.0 {
            return;
        }
        self.reported_usage = Some(next.clone());
        self.last_usage_at = now_ms;
        out.push(StreamChunk::Usage { usage: next });
    }

    fn finish(&mut self, now_ms: f64, out: &mut Vec<StreamChunk>) -> Result<(), ReplayError> {
        if !self.saw_terminal && self.finish_reason.is_none() {
            return Err(ReplayError::Incomplete);
        }
        // 流结束前强冲一次，保证实时样本与最终返回值同值
        self.emit_usage(now_ms, true, out);
        out.push(StreamChunk::Finished {
            reason: self.finish_reason.clone(),
        });
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// openai-responses
// ---------------------------------------------------------------------------

#[derive(Default)]
struct ResponsesState {
    /// 插入顺序 = Node 的 `Map` 顺序（参数增量总是加到最后一个插入的调用上）
    calls: Vec<(String, CallState)>,
    completed: Vec<String>,
    sampler: ProgressSampler,
    reported_usage: Option<TokenUsage>,
    finish_reason: Option<String>,
    saw_terminal: bool,
}

impl ResponsesState {
    fn on_frame(&mut self, data: &str, out: &mut Vec<StreamChunk>) -> Result<bool, ReplayError> {
        if data == "[DONE]" {
            self.saw_terminal = true;
            return Ok(false);
        }
        let Some(parsed) = parse(data) else {
            return Ok(false);
        };
        if let Some(message) = error_message(&parsed) {
            return Err(ReplayError::Provider(message.to_owned()));
        }
        let kind = parsed.get("type").and_then(Value::as_str).unwrap_or("");
        if kind == "response.failed" {
            // Node 用 `??`：缺字段才回落，空串原样保留
            let message = parsed
                .get("response")
                .and_then(|response| response.get("error"))
                .and_then(|error| error.get("message"))
                .and_then(Value::as_str)
                .unwrap_or("Model response failed.");
            return Err(ReplayError::Provider(message.to_owned()));
        }
        let terminal = kind == "response.completed" || kind == "response.incomplete";
        if terminal {
            self.saw_terminal = true;
        }

        if kind == "response.reasoning_summary_text.delta" {
            let Some(delta) = text(parsed.get("delta")) else {
                return Ok(false);
            };
            out.push(StreamChunk::Thinking {
                delta: delta.to_owned(),
            });
            return Ok(true);
        }
        // 原始 reasoning 增量 / reasoning output item：只算「有进展」，不进结果
        if kind == "response.reasoning_text.delta" {
            return Ok(text(parsed.get("delta")).is_some());
        }
        if (kind == "response.output_item.added" || kind == "response.output_item.done")
            && parsed
                .get("item")
                .and_then(|item| item.get("type"))
                .and_then(Value::as_str)
                == Some("reasoning")
        {
            return Ok(true);
        }
        if kind == "response.output_text.delta" {
            let Some(delta) = text(parsed.get("delta")) else {
                return Ok(false);
            };
            out.push(StreamChunk::Text {
                delta: delta.to_owned(),
            });
            return Ok(true);
        }
        if (kind == "response.output_item.added" || kind == "response.output_item.done")
            && parsed
                .get("item")
                .and_then(|item| item.get("type"))
                .and_then(Value::as_str)
                == Some("function_call")
        {
            let item = parsed.get("item").cloned().unwrap_or(Value::Null);
            self.register_call(&item, kind == "response.output_item.done", out);
            return Ok(false);
        }
        if terminal {
            // 终态 output 兜底：部分网关不流 added/delta，只在 completed 里给完整调用
            if let Some(output) = parsed
                .get("response")
                .and_then(|response| response.get("output"))
                .and_then(Value::as_array)
            {
                for item in output {
                    if item.get("type").and_then(Value::as_str) == Some("function_call") {
                        let item = item.clone();
                        self.register_call(&item, true, out);
                    }
                }
            }
        }
        if kind == "response.function_call_arguments.delta" {
            let Some(delta) = text(parsed.get("delta")) else {
                return Ok(false);
            };
            let Some((_, call)) = self.calls.last_mut() else {
                return Ok(false);
            };
            call.arguments.push_str(delta);
            if let Some(progress) = sample_of_responses(&mut self.sampler, &self.calls, false) {
                out.push(StreamChunk::ToolProgress(progress));
            }
            let complete = self
                .calls
                .last()
                .is_some_and(|(_, call)| !self.completed.contains(&call.id) && call.complete());
            if complete {
                let call = self.calls.last().expect("checked above").1.clone();
                self.completed.push(call.id.clone());
                out.push(StreamChunk::ToolCallComplete {
                    call: call.snapshot(),
                });
            }
            return Ok(true);
        }
        if terminal {
            if let Some(reported) = parsed
                .get("response")
                .and_then(|response| response.get("usage"))
                .filter(|usage| truthy(Some(usage)))
            {
                let usage = responses_usage(reported);
                if self.reported_usage.as_ref() != Some(&usage) {
                    self.reported_usage = Some(usage.clone());
                    out.push(StreamChunk::Usage { usage });
                }
            }
            let response = parsed.get("response");
            if kind == "response.incomplete"
                || (response
                    .and_then(|response| response.get("status"))
                    .and_then(Value::as_str)
                    == Some("incomplete")
                    && kind != "response.completed")
            {
                let reason = response
                    .and_then(|response| response.get("incomplete_details"))
                    .and_then(|details| details.get("reason"))
                    .and_then(Value::as_str);
                self.finish_reason = Some(
                    if reason == Some("max_output_tokens") {
                        "length"
                    } else {
                        "stop"
                    }
                    .to_owned(),
                );
            }
        }
        Ok(false)
    }

    /// `registerToolCall`：按 `call_id ?? item.id` 合并；`complete` 时参数整段替换。
    fn register_call(&mut self, item: &Value, complete: bool, out: &mut Vec<StreamChunk>) {
        let call_id = item.get("call_id").and_then(Value::as_str);
        let item_id = item.get("id").and_then(Value::as_str);
        let primary = call_id.or(item_id).unwrap_or("");
        if primary.is_empty() {
            return;
        }
        let existing = self
            .calls
            .iter()
            .position(|(key, _)| key == primary)
            .or_else(|| {
                [call_id, item_id]
                    .into_iter()
                    .flatten()
                    .filter(|key| !key.is_empty())
                    .find_map(|key| self.calls.iter().position(|(stored, _)| stored == key))
            });
        let call = match existing {
            Some(position) => {
                let (key, mut call) = self.calls.remove(position);
                if let Some(id) = call_id.filter(|id| !id.is_empty()) {
                    call.id = id.to_owned();
                }
                if let Some(name) = text(item.get("name")) {
                    call.name = name.to_owned();
                }
                if complete {
                    if let Some(arguments) = item.get("arguments").and_then(Value::as_str) {
                        call.arguments = arguments.to_owned();
                    }
                }
                let new_key = if call.id.is_empty() {
                    primary.to_owned()
                } else {
                    call.id.clone()
                };
                // Node 的 Map.set 对已存在的键保持原位置；换键时是 delete + set（挪到末尾）
                if new_key == key {
                    self.calls.insert(position, (new_key, call.clone()));
                } else {
                    self.calls.push((new_key, call.clone()));
                }
                call
            }
            None => {
                let call = CallState {
                    id: call_id.unwrap_or(primary).to_owned(),
                    name: text(item.get("name")).unwrap_or_default().to_owned(),
                    arguments: if complete {
                        item.get("arguments")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned()
                    } else {
                        String::new()
                    },
                };
                self.calls.push((primary.to_owned(), call.clone()));
                call
            }
        };

        if let Some(progress) = sample_of_responses(&mut self.sampler, &self.calls, complete) {
            out.push(StreamChunk::ToolProgress(progress));
        }
        // 只有拿到真实 call_id 才允许提前执行：item.id 不是 function_call_output 的配对键
        let has_call_id = call_id.is_some_and(|id| !id.is_empty());
        if has_call_id && !self.completed.contains(&call.id) && call.complete() {
            self.completed.push(call.id.clone());
            out.push(StreamChunk::ToolCallComplete {
                call: call.snapshot(),
            });
        }
    }

    fn finish(&mut self, out: &mut Vec<StreamChunk>) -> Result<(), ReplayError> {
        if !self.saw_terminal {
            return Err(ReplayError::Incomplete);
        }
        out.push(StreamChunk::Finished {
            reason: self.finish_reason.clone(),
        });
        Ok(())
    }
}

fn sample_of_responses(
    sampler: &mut ProgressSampler,
    calls: &[(String, CallState)],
    force: bool,
) -> Option<ToolCallProgress> {
    let values: Vec<&CallState> = calls.iter().map(|(_, call)| call).collect();
    sampler.sample(&values, force)
}

fn responses_usage(reported: &Value) -> TokenUsage {
    let details = reported.get("input_tokens_details");
    let cached = number(details.and_then(|details| details.get("cached_tokens")));
    let cache_write = number(details.and_then(|details| details.get("cache_write_tokens")));
    let input = number(reported.get("input_tokens"));
    TokenUsage {
        // input_tokens 已包含缓存命中部分，原样作为总输入
        input_tokens: count(input),
        // 扣掉 cached 与 write 才是真正没走缓存的输入
        uncached_input_tokens: count(
            input
                .map(|value| (value - cached.unwrap_or(0.0) - cache_write.unwrap_or(0.0)).max(0.0)),
        ),
        output_tokens: count(number(reported.get("output_tokens"))),
        cache_read_tokens: count(cached),
        cache_write_tokens: count(cache_write),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_path_uses_the_earliest_closed_string() {
        assert_eq!(
            partial_path(r#"{"file_path":"a.txt","path":"b.txt"}"#).as_deref(),
            Some("a.txt")
        );
        assert_eq!(
            partial_path(r#"{"path":"a\"b"#).as_deref(),
            None,
            "未闭合的字符串不能提前显示"
        );
        assert_eq!(partial_path(r#"{"path":""}"#), None);
        assert_eq!(
            partial_path(r#"{"path" : "src/x.rs"}"#).as_deref(),
            Some("src/x.rs")
        );
    }

    #[test]
    fn progress_sampler_mirrors_the_node_threshold() {
        let mut sampler = ProgressSampler::default();
        let calls = [CallState {
            id: "a".to_owned(),
            name: "read_file".to_owned(),
            arguments: "x".repeat(600),
        }];
        let values: Vec<&CallState> = calls.iter().collect();
        assert!(sampler.sample(&values, false).is_some());
        assert!(sampler.sample(&values, false).is_none());
        assert!(sampler.sample(&values, true).is_some());
    }
}
