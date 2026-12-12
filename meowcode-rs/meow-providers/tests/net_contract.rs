//! 网络层的契约测试：重试、三个 SSE 预算、`[DONE]` 取消、降级阶梯的发送循环，
//! 以及一条真正走 socket 的 `reqwest` 回放用例。
//!
//! 不发真实网络请求：除最后一条用本地 loopback 起一个一次性 HTTP 服务外，
//! 传输层都换成 [`StubTransport`]，按脚本回放响应头与分块。

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::future::BoxFuture;
use futures_util::stream;
use meow_providers::anthropic_outbound::{CacheLevel, DegradeState};
use meow_providers::net::{
    ByteStream, CancelToken, Client, HttpRequest, HttpResponse, NetError, Protocol,
    ReqwestTransport, RetryDecision, RetryOptions, SendOptions, SseOptions, StreamRequest,
    Transport, TransportError, anthropic_degrade_step, frame_data, is_done_frame, read_sse_frames,
    replay_for, responses_should_resend_full, with_attempt_headers,
};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

// ---------------------------------------------------------------------------
// 桩传输
// ---------------------------------------------------------------------------

#[derive(Clone)]
enum Reply {
    /// 正常响应：状态码 + 头 + 一次性吐完的分块。
    Response {
        status: u16,
        headers: Vec<(String, String)>,
        chunks: Vec<Vec<u8>>,
    },
    /// 分块之间带延迟（测三个预算用）——只在 `read_sse_frames` 的用例里直接用
    /// [`delayed_stream`]，发送层不需要它。
    /// 传输层失败。
    Fail(String),
    /// 永远不返回（测等待响应头的超时）。
    Hang,
}

#[derive(Default)]
struct StubTransport {
    calls: Mutex<Vec<HttpRequest>>,
    script: Mutex<VecDeque<Reply>>,
}

impl StubTransport {
    fn new(script: Vec<Reply>) -> Arc<Self> {
        Arc::new(Self {
            calls: Mutex::new(Vec::new()),
            script: Mutex::new(script.into()),
        })
    }

    fn calls(&self) -> Vec<HttpRequest> {
        self.calls.lock().expect("calls lock").clone()
    }

    fn call_count(&self) -> usize {
        self.calls.lock().expect("calls lock").len()
    }
}

fn chunk_stream(chunks: Vec<Vec<u8>>) -> ByteStream {
    Box::pin(stream::iter(chunks.into_iter().map(Ok)))
}

fn delayed_stream(chunks: Vec<(u64, Vec<u8>)>) -> ByteStream {
    Box::pin(stream::unfold(chunks.into_iter(), |mut rest| async move {
        let (delay_ms, bytes) = rest.next()?;
        if delay_ms > 0 {
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
        }
        Some((Ok(bytes), rest))
    }))
}

impl Transport for StubTransport {
    fn send<'a>(
        &'a self,
        request: HttpRequest,
    ) -> BoxFuture<'a, Result<HttpResponse, TransportError>> {
        self.calls.lock().expect("calls lock").push(request);
        let reply = self.script.lock().expect("script lock").pop_front();
        Box::pin(async move {
            match reply {
                Some(Reply::Response {
                    status,
                    headers,
                    chunks,
                }) => Ok(HttpResponse {
                    status,
                    headers,
                    body: chunk_stream(chunks),
                }),
                Some(Reply::Fail(message)) => Err(TransportError::Connect(message)),
                Some(Reply::Hang) | None => std::future::pending().await,
            }
        })
    }
}

/// 请求 id 递增，方便断言「每次尝试一个独立 id」。
fn counting_client(transport: Arc<dyn Transport>) -> Client {
    let counter = Arc::new(Mutex::new(0u32));
    Client::with_request_ids(
        transport,
        Arc::new(move || {
            let mut guard = counter.lock().expect("counter lock");
            *guard += 1;
            format!("req-{guard}")
        }),
    )
}

fn fast_retry() -> RetryOptions {
    RetryOptions {
        attempts: 3,
        base_delay_ms: 1,
        max_delay_ms: 2,
        timeout_ms: 5_000,
    }
}

fn post(url: &str, body: Value) -> StreamRequest {
    StreamRequest::post(
        url,
        vec![("content-type".to_owned(), "application/json".to_owned())],
        body,
    )
}

fn sse(frames: &[&str]) -> Vec<u8> {
    let mut text = String::new();
    for frame in frames {
        text.push_str("data: ");
        text.push_str(frame);
        text.push_str("\n\n");
    }
    text.into_bytes()
}

// ---------------------------------------------------------------------------
// fetchWithRetry
// ---------------------------------------------------------------------------

#[tokio::test]
async fn every_attempt_gets_its_own_request_id_and_the_meowcode_user_agent() {
    let transport = StubTransport::new(vec![
        Reply::Response {
            status: 500,
            headers: Vec::new(),
            chunks: Vec::new(),
        },
        Reply::Response {
            status: 502,
            headers: Vec::new(),
            chunks: Vec::new(),
        },
        Reply::Response {
            status: 200,
            headers: Vec::new(),
            chunks: Vec::new(),
        },
    ]);
    let client = counting_client(transport.clone());
    let response = client
        .fetch_with_retry(
            &post("https://api.example.com/v1", json!({})).to_http(),
            &fast_retry(),
            None,
        )
        .await
        .expect("the third attempt succeeds");
    assert_eq!(response.status, 200);

    let calls = transport.calls();
    assert_eq!(calls.len(), 3);
    let ids: Vec<String> = calls
        .iter()
        .map(|call| {
            meow_providers::net::header_value(&call.headers, "x-request-id")
                .expect("x-request-id")
                .to_owned()
        })
        .collect();
    assert_eq!(ids, vec!["req-1", "req-2", "req-3"]);
    for call in &calls {
        let agent = meow_providers::net::header_value(&call.headers, "user-agent").expect("ua");
        assert!(
            agent.starts_with("MeowCode/"),
            "unexpected user-agent: {agent}"
        );
        assert!(agent.contains("https://github.com/MuLiuSaMa/MeowCode"));
    }
}

#[tokio::test]
async fn a_user_supplied_request_id_and_user_agent_are_kept() {
    let transport = StubTransport::new(vec![Reply::Response {
        status: 200,
        headers: Vec::new(),
        chunks: Vec::new(),
    }]);
    let client = counting_client(transport.clone());
    let mut request = post("https://api.example.com/v1", json!({})).to_http();
    request
        .headers
        .push(("X-Request-Id".to_owned(), "mine".to_owned()));
    request
        .headers
        .push(("User-Agent".to_owned(), "custom".to_owned()));
    client
        .fetch_with_retry(&request, &fast_retry(), None)
        .await
        .expect("ok");

    let calls = transport.calls();
    assert_eq!(calls.len(), 1);
    // 大小写不敏感地认「已经有了」：既不覆盖，也不追加
    assert_eq!(calls[0].headers.len(), request.headers.len());
    assert_eq!(
        meow_providers::net::header_value(&calls[0].headers, "x-request-id"),
        Some("mine")
    );
    assert_eq!(
        meow_providers::net::header_value(&calls[0].headers, "user-agent"),
        Some("custom")
    );
}

#[tokio::test]
async fn a_retryable_status_on_the_last_attempt_is_returned_as_is() {
    let transport = StubTransport::new(vec![
        Reply::Response {
            status: 503,
            headers: Vec::new(),
            chunks: Vec::new(),
        };
        3
    ]);
    let client = counting_client(transport.clone());
    let response = client
        .fetch_with_retry(
            &post("https://api.example.com/v1", json!({})).to_http(),
            &fast_retry(),
            None,
        )
        .await
        .expect("the last attempt still yields a response");
    assert_eq!(response.status, 503);
    assert_eq!(transport.call_count(), 3);
}

#[tokio::test]
async fn non_retryable_statuses_are_returned_on_the_first_attempt() {
    for status in [400u16, 401, 404, 422, 501] {
        let transport = StubTransport::new(vec![Reply::Response {
            status,
            headers: Vec::new(),
            chunks: Vec::new(),
        }]);
        let client = counting_client(transport.clone());
        let response = client
            .fetch_with_retry(
                &post("https://api.example.com/v1", json!({})).to_http(),
                &fast_retry(),
                None,
            )
            .await
            .expect("a response");
        assert_eq!(response.status, status);
        assert_eq!(transport.call_count(), 1, "{status} must not be retried");
    }
}

#[tokio::test]
async fn a_retry_after_header_is_honoured() {
    let transport = StubTransport::new(vec![
        Reply::Response {
            status: 429,
            headers: vec![("Retry-After".to_owned(), "0".to_owned())],
            chunks: Vec::new(),
        },
        Reply::Response {
            status: 200,
            headers: Vec::new(),
            chunks: Vec::new(),
        },
    ]);
    let client = counting_client(transport.clone());
    let started = tokio::time::Instant::now();
    let response = client
        .fetch_with_retry(
            &post("https://api.example.com/v1", json!({})).to_http(),
            &fast_retry(),
            None,
        )
        .await
        .expect("ok");
    assert_eq!(response.status, 200);
    assert_eq!(transport.call_count(), 2);
    // Retry-After: 0 → 立刻重试；指数退避被 `??` 挡住，不会等到 1ms 之外
    assert!(started.elapsed() < Duration::from_millis(200));
}

#[tokio::test]
async fn transport_failures_retry_then_surface_the_last_error() {
    let transport = StubTransport::new(vec![
        Reply::Fail("dns".to_owned()),
        Reply::Fail("reset".to_owned()),
        Reply::Fail("eof".to_owned()),
    ]);
    let client = counting_client(transport.clone());
    let error = client
        .fetch_with_retry(
            &post("https://api.example.com/v1", json!({})).to_http(),
            &fast_retry(),
            None,
        )
        .await
        .expect_err("all attempts fail");
    assert_eq!(transport.call_count(), 3);
    assert!(matches!(error, NetError::Transport(ref message) if message == "eof"));
}

#[tokio::test]
async fn waiting_for_the_headers_times_out_without_retrying() {
    let transport = StubTransport::new(vec![Reply::Hang, Reply::Hang, Reply::Hang]);
    let client = counting_client(transport.clone());
    let options = RetryOptions {
        attempts: 3,
        base_delay_ms: 1,
        max_delay_ms: 2,
        timeout_ms: 60,
    };
    let error = client
        .fetch_with_retry(
            &post("https://api.example.com/v1", json!({})).to_http(),
            &options,
            None,
        )
        .await
        .expect_err("times out");
    assert_eq!(
        error,
        NetError::ResponseTimeout { timeout_ms: 60 },
        "超时直接失败，不进入重试等待"
    );
    assert_eq!(transport.call_count(), 1);
}

#[tokio::test]
async fn a_cancelled_request_stops_before_it_is_sent() {
    let transport = StubTransport::new(vec![Reply::Hang]);
    let client = counting_client(transport.clone());
    let cancel = CancelToken::new();
    cancel.cancel();
    let error = client
        .fetch_with_retry(
            &post("https://api.example.com/v1", json!({})).to_http(),
            &fast_retry(),
            Some(&cancel),
        )
        .await
        .expect_err("aborted");
    assert_eq!(error, NetError::Aborted);
    assert_eq!(transport.call_count(), 0);
}

// ---------------------------------------------------------------------------
// readSseFrames
// ---------------------------------------------------------------------------

#[tokio::test]
async fn done_cancels_the_stream_and_the_tail_is_dropped() {
    let body = chunk_stream(vec![
        b"data: {\"choices\":[{\"delta\":{\"content\":\"a\"}}]}\n\n".to_vec(),
        b"data: [DONE]\n\ndata: {\"choices\":[{\"delta\":{\"content\":\"never\"}}]}\n\n".to_vec(),
    ]);
    let mut frames: Vec<String> = Vec::new();
    let read = read_sse_frames(
        body,
        &mut |data| {
            frames.push(data.to_owned());
            false
        },
        &SseOptions::default(),
        None,
    )
    .await
    .expect("reads");
    assert!(read.saw_done);
    // `[DONE]` 之后 cancel 并 return：同一块里后面的行不再处理
    assert_eq!(
        frames,
        vec![
            "{\"choices\":[{\"delta\":{\"content\":\"a\"}}]}".to_owned(),
            "[DONE]".to_owned()
        ]
    );
    // 原始分块原样留着（交给 replay）
    assert_eq!(read.chunks.len(), 2);
}

#[tokio::test]
async fn a_trailing_line_without_a_newline_still_counts() {
    let body = chunk_stream(vec![b"data: [DONE]".to_vec()]);
    let mut seen = 0;
    let read = read_sse_frames(
        body,
        &mut |_| {
            seen += 1;
            false
        },
        &SseOptions::default(),
        None,
    )
    .await
    .expect("reads");
    assert!(read.saw_done);
    assert_eq!(seen, 1);
}

#[tokio::test]
async fn non_data_lines_and_keepalives_never_reach_the_callback() {
    let body = chunk_stream(vec![
        b": keepalive\n\nevent: ping\ndata: {\"a\":1}\n".to_vec(),
    ]);
    let mut frames = Vec::new();
    read_sse_frames(
        body,
        &mut |data| {
            frames.push(data.to_owned());
            false
        },
        &SseOptions::default(),
        None,
    )
    .await
    .expect("reads");
    assert_eq!(frames, vec!["{\"a\":1}".to_owned()]);
}

#[tokio::test]
async fn the_first_token_budget_holds_until_a_content_frame_arrives() {
    // 首帧 200ms、空闲 20ms：metadata 帧（onFrame 返回 false）不能把预算降到 20ms
    let body = delayed_stream(vec![
        (0, b"data: {\"type\":\"ping\"}\n\n".to_vec()),
        (60, b"data: {\"type\":\"ping\"}\n\n".to_vec()),
        (0, b"data: [DONE]\n\n".to_vec()),
    ]);
    let options = SseOptions {
        first_token_timeout_ms: 400,
        idle_timeout_ms: 20,
        no_progress_timeout_ms: 0,
    };
    let read = read_sse_frames(body, &mut |_| false, &options, None)
        .await
        .expect("metadata frames keep the first-token budget alive");
    assert!(read.saw_done);
}

#[tokio::test]
async fn the_first_token_budget_still_fires_when_nothing_comes() {
    let body = delayed_stream(vec![(400, b"data: {}\n\n".to_vec())]);
    let options = SseOptions {
        first_token_timeout_ms: 60,
        idle_timeout_ms: 20,
        no_progress_timeout_ms: 0,
    };
    let error = read_sse_frames(body, &mut |_| false, &options, None)
        .await
        .expect_err("stalls");
    assert_eq!(error, NetError::StreamStalled { budget_ms: 60 });
}

#[tokio::test]
async fn the_idle_budget_takes_over_after_the_first_content_frame() {
    let body = delayed_stream(vec![
        (0, b"data: {\"delta\":\"a\"}\n\n".to_vec()),
        (200, b"data: {\"delta\":\"b\"}\n\n".to_vec()),
    ]);
    let options = SseOptions {
        first_token_timeout_ms: 5_000,
        idle_timeout_ms: 60,
        no_progress_timeout_ms: 0,
    };
    let error = read_sse_frames(body, &mut |_| true, &options, None)
        .await
        .expect_err("stalls");
    // 首个内容帧把预算从 5000 切到 60
    assert_eq!(error, NetError::StreamStalled { budget_ms: 60 });
}

#[tokio::test]
async fn keepalive_bytes_keep_the_idle_budget_alive_after_content_started() {
    // 首个内容帧之后只剩 keepalive 注释（不是 data 帧），但字节还在流 → 连接没死。
    // 长思考的推理模型会这样停几十秒，不能被当成半死连接。
    let body = delayed_stream(vec![
        (0, b"data: {\"delta\":\"a\"}\n\n".to_vec()),
        (40, b": ping\n\n".to_vec()),
        (40, b": ping\n\n".to_vec()),
        (40, b": ping\n\n".to_vec()),
        (0, b"data: [DONE]\n\n".to_vec()),
    ]);
    let options = SseOptions {
        first_token_timeout_ms: 5_000,
        idle_timeout_ms: 100,
        no_progress_timeout_ms: 0,
    };
    let read = read_sse_frames(body, &mut |data| data.contains("\"delta\""), &options, None)
        .await
        .expect("keepalive bytes keep the stream alive");
    assert!(read.saw_done);
}

#[tokio::test]
async fn keepalive_bytes_do_not_extend_the_first_token_budget() {
    // 首帧阶段不能靠注释帧无限拖：内容永远没开始，仍按首帧预算报错
    let body = delayed_stream(vec![
        (0, b": ping\n\n".to_vec()),
        (40, b": ping\n\n".to_vec()),
        (40, b": ping\n\n".to_vec()),
    ]);
    let options = SseOptions {
        first_token_timeout_ms: 60,
        idle_timeout_ms: 5_000,
        no_progress_timeout_ms: 0,
    };
    let error = read_sse_frames(body, &mut |_| true, &options, None)
        .await
        .expect_err("stalls");
    assert_eq!(error, NetError::StreamStalled { budget_ms: 60 });
}

#[tokio::test]
async fn the_no_progress_cap_stops_a_dripping_stream() {
    // 一直有帧（空闲预算续着），但没有新内容（无进展上限不续）
    let body = delayed_stream(vec![
        (0, b"data: {\"type\":\"ping\"}\n\n".to_vec()),
        (30, b"data: {\"type\":\"ping\"}\n\n".to_vec()),
        (30, b"data: {\"type\":\"ping\"}\n\n".to_vec()),
        (30, b"data: {\"type\":\"ping\"}\n\n".to_vec()),
        (30, b"data: {\"type\":\"ping\"}\n\n".to_vec()),
        (30, b"data: {\"type\":\"ping\"}\n\n".to_vec()),
    ]);
    let options = SseOptions {
        first_token_timeout_ms: 5_000,
        idle_timeout_ms: 5_000,
        no_progress_timeout_ms: 90,
    };
    let error = read_sse_frames(body, &mut |_| false, &options, None)
        .await
        .expect_err("no progress");
    assert_eq!(error, NetError::NoProgress { cap_ms: 90 });
}

#[tokio::test]
async fn a_content_frame_rearms_the_no_progress_cap() {
    let body = delayed_stream(vec![
        (0, b"data: {\"delta\":\"a\"}\n\n".to_vec()),
        (60, b"data: {\"delta\":\"b\"}\n\n".to_vec()),
        (60, b"data: {\"delta\":\"c\"}\n\n".to_vec()),
        (0, b"data: [DONE]\n\n".to_vec()),
    ]);
    let options = SseOptions {
        first_token_timeout_ms: 5_000,
        idle_timeout_ms: 5_000,
        no_progress_timeout_ms: 120,
    };
    let read = read_sse_frames(body, &mut |_| true, &options, None)
        .await
        .expect("progress keeps the stream alive");
    assert!(read.saw_done);
}

#[tokio::test]
async fn a_cancelled_stream_stops_reading() {
    let body = delayed_stream(vec![(5_000, b"data: {}\n\n".to_vec())]);
    let cancel = CancelToken::new();
    let token = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(30)).await;
        token.cancel();
    });
    let error = read_sse_frames(body, &mut |_| false, &SseOptions::default(), Some(&cancel))
        .await
        .expect_err("aborted");
    assert_eq!(error, NetError::Aborted);
}

// ---------------------------------------------------------------------------
// 发出去 → 读回帧 → 交给 replay
// ---------------------------------------------------------------------------

#[tokio::test]
async fn the_outbound_body_is_sent_and_the_frames_reach_the_replay_parser() {
    let frames = sse(&[
        "{\"choices\":[{\"delta\":{\"content\":\"你\"}}]}",
        "{\"choices\":[{\"delta\":{\"content\":\"好\"}}]}",
        "{\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}",
        "[DONE]",
    ]);
    let transport = StubTransport::new(vec![Reply::Response {
        status: 200,
        headers: vec![("content-type".to_owned(), "text/event-stream".to_owned())],
        chunks: vec![frames],
    }]);
    let client = counting_client(transport.clone());
    let request = post(
        "https://api.example.com/v1/chat/completions",
        json!({ "model": "m", "messages": [{ "role": "user", "content": "hi" }], "stream": true }),
    );
    let outcome = client
        .stream_model(
            &request,
            Protocol::ChatCompletions,
            false,
            &SendOptions::default(),
            &mut |_| false,
        )
        .await
        .expect("streams");

    assert_eq!(outcome.message.content.as_deref(), Some("你好"));
    assert_eq!(outcome.finish_reason.as_deref(), Some("stop"));

    // 发出去的字节就是出站请求体，键序不变
    let calls = transport.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].method, "POST");
    assert_eq!(
        String::from_utf8(calls[0].body.clone()).expect("utf8"),
        "{\"model\":\"m\",\"messages\":[{\"role\":\"user\",\"content\":\"hi\"}],\"stream\":true}"
    );
}

#[tokio::test]
async fn a_failed_request_reports_the_status_and_the_body() {
    let transport = StubTransport::new(vec![Reply::Response {
        status: 400,
        headers: Vec::new(),
        chunks: vec![b"{\"error\":{\"message\":\"boom\"}}".to_vec()],
    }]);
    let client = counting_client(transport);
    let error = client
        .stream_model(
            &post(
                "https://api.example.com/v1/messages",
                json!({ "model": "m" }),
            ),
            Protocol::AnthropicMessages,
            false,
            &SendOptions::default(),
            &mut |_| false,
        )
        .await
        .expect_err("provider refused");
    assert_eq!(
        error,
        NetError::Request {
            status: 400,
            body: "{\"error\":{\"message\":\"boom\"}}".to_owned(),
        }
    );
}

#[tokio::test]
async fn an_incomplete_stream_becomes_a_replay_error() {
    let transport = StubTransport::new(vec![Reply::Response {
        status: 200,
        headers: Vec::new(),
        chunks: vec![sse(&["{\"choices\":[{\"delta\":{\"content\":\"x\"}}]}"])],
    }]);
    let client = counting_client(transport);
    let error = client
        .stream_model(
            &post("https://api.example.com/v1/chat/completions", json!({})),
            Protocol::ChatCompletions,
            false,
            &SendOptions::default(),
            &mut |_| false,
        )
        .await
        .expect_err("no terminal frame");
    assert_eq!(
        error,
        NetError::Replay(meow_providers::ReplayError::Incomplete)
    );
}

// ---------------------------------------------------------------------------
// 降级阶梯的发送循环（判定是纯函数，这里验「判定 → 重发」接起来之后的行为）
// ---------------------------------------------------------------------------

fn anthropic_provider() -> Value {
    json!({
        "id": "gw",
        "protocol": "anthropic-messages",
        "baseUrl": "https://api.anthropic.com",
        "model": "claude-sonnet-4-5",
    })
}

/// 按 Node 的发送循环跑一遍：每次失败喂给 `anthropic_degrade_step`，把重发的请求体记下来。
fn run_anthropic_ladder(
    failures: &[(u16, &str)],
    initial: DegradeState,
) -> (Vec<Value>, Vec<meow_providers::net::DegradeNote>) {
    let provider = anthropic_provider();
    let url = "https://api.anthropic.com/v1/messages";
    let messages = vec![json!({ "role": "user", "content": "hi" })];
    let tools: Vec<Value> = Vec::new();
    let plan = meow_providers::cache_plan::resolve_cache_plan(&provider, false);

    let mut state = meow_providers::net::AnthropicDegradeState::initial(initial);
    let mut bodies = Vec::new();
    let mut notes = Vec::new();
    let mut step = 0usize;

    loop {
        let body = meow_providers::anthropic_outbound::build_request(
            &meow_providers::anthropic_outbound::Request {
                provider: &provider,
                url,
                messages: &messages,
                tools: &tools,
                tool_choice: None,
                tool_cache_anchor: None,
                prefix_reuse: false,
                context_editing: None,
                plan: &plan,
                state: state.request_state(state.use_thinking),
            },
        );
        bodies.push(body);

        let Some((status, text)) = failures.get(step) else {
            break;
        };
        step += 1;
        let Some(resend) = anthropic_degrade_step(*status, text, state) else {
            break;
        };
        notes.push(resend.note);
        state = resend.next;
    }
    (bodies, notes)
}

#[test]
fn the_ladder_sends_one_body_per_level_and_stops_after_two_cache_rounds() {
    let initial = DegradeState {
        cache_level: CacheLevel::Full,
        use_thinking: false,
        history_thinking_stripped: false,
        context_editing_on: false,
    };
    let (bodies, notes) = run_anthropic_ladder(
        &[
            (400, "cache_control: too many breakpoints"),
            (400, "unknown field cache_control"),
            // 第三具之后不再降级
            (400, "unknown field cache_control"),
        ],
        initial,
    );
    assert_eq!(bodies.len(), 3, "full → minimal → off，最多两圈");
    assert_eq!(
        notes,
        vec![
            meow_providers::net::DegradeNote::GatewayMinimalCache,
            meow_providers::net::DegradeNote::CacheControlUnsupported,
        ]
    );
    // full 档带 cache_control，off 档一个都不带
    assert!(bodies[0].to_string().contains("cache_control"));
    assert!(bodies[1].to_string().contains("cache_control"));
    assert!(!bodies[2].to_string().contains("cache_control"));
}

#[test]
fn a_failure_that_does_not_match_any_pattern_stops_after_one_body() {
    let initial = DegradeState {
        cache_level: CacheLevel::Full,
        use_thinking: false,
        history_thinking_stripped: false,
        context_editing_on: false,
    };
    let (bodies, notes) = run_anthropic_ladder(&[(400, "model not found")], initial);
    assert_eq!(bodies.len(), 1);
    assert!(notes.is_empty());
}

#[test]
fn the_responses_chain_resends_once_on_400_and_404() {
    assert!(responses_should_resend_full(400, true));
    assert!(responses_should_resend_full(404, true));
    assert!(!responses_should_resend_full(422, true));
    assert!(!responses_should_resend_full(500, true));
    assert!(!responses_should_resend_full(400, false));

    // 全量重发的那一具不带 previous_response_id，但仍 store:true
    let provider = json!({
        "protocol": "openai-responses",
        "baseUrl": "https://api.openai.com/v1",
        "model": "gpt-5",
        "incremental": { "responseId": "resp_1", "fromIndex": 1 },
    });
    let messages = vec![
        json!({ "role": "user", "content": "一" }),
        json!({ "role": "user", "content": "二" }),
    ];
    let tools: Vec<Value> = Vec::new();
    let incremental =
        meow_providers::responses::build_body_with(&provider, &messages, &tools, None, None, false);
    let full =
        meow_providers::responses::build_body_with(&provider, &messages, &tools, None, None, true);
    assert_eq!(
        incremental
            .get("previous_response_id")
            .and_then(Value::as_str),
        Some("resp_1")
    );
    assert!(full.get("previous_response_id").is_none());
    assert_eq!(full.get("store"), Some(&Value::Bool(true)));
}

// ---------------------------------------------------------------------------
// 真的走一次 socket：reqwest + rustls 之外的 HTTP/1.1 明文回放
// ---------------------------------------------------------------------------

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// 起一个一次性 HTTP/1.1 服务：读完整请求，回一段固定的响应。
///
/// 返回 `(url, JoinHandle)`——**先**发请求、**再** `await` 那个 handle，
/// 否则服务任务会一直卡在 `accept()` 上。
#[allow(clippy::type_complexity)]
async fn spawn_server(
    response_head: String,
    response_body: Vec<u8>,
) -> (
    String,
    tokio::task::JoinHandle<(String, Vec<(String, String)>, Vec<u8>)>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let handle = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        let mut buffer = Vec::new();
        let head_end = loop {
            let mut chunk = [0u8; 4096];
            let read = socket.read(&mut chunk).await.expect("read head");
            assert!(read > 0, "client closed before sending the head");
            buffer.extend_from_slice(&chunk[..read]);
            if let Some(index) = find_subslice(&buffer, b"\r\n\r\n") {
                break index + 4;
            }
        };
        let head = String::from_utf8_lossy(&buffer[..head_end]).into_owned();
        let mut lines = head.split("\r\n");
        let request_line = lines.next().unwrap_or_default().to_owned();
        let mut headers = Vec::new();
        let mut content_length = 0usize;
        for line in lines {
            if line.is_empty() {
                break;
            }
            if let Some((name, value)) = line.split_once(':') {
                let name = name.trim().to_owned();
                let value = value.trim().to_owned();
                if name.eq_ignore_ascii_case("content-length") {
                    content_length = value.parse().unwrap_or(0);
                }
                headers.push((name, value));
            }
        }
        let mut body = buffer[head_end..].to_vec();
        while body.len() < content_length {
            let mut chunk = [0u8; 4096];
            let read = socket.read(&mut chunk).await.expect("read body");
            assert!(read > 0, "client closed before sending the whole body");
            body.extend_from_slice(&chunk[..read]);
        }
        body.truncate(content_length);

        let mut out = response_head.into_bytes();
        out.extend_from_slice(&response_body);
        socket.write_all(&out).await.expect("write response");
        socket.flush().await.expect("flush");
        (request_line, headers, body)
    });
    (format!("http://{addr}"), handle)
}

#[tokio::test]
async fn the_reqwest_transport_sends_the_request_and_reads_the_sse_stream() {
    let frames = sse(&[
        "{\"choices\":[{\"delta\":{\"content\":\"你好\"}}]}",
        "{\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}",
        "[DONE]",
    ]);
    let head = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        frames.len()
    );
    let (url, server) = spawn_server(head, frames).await;

    let transport = ReqwestTransport::new(None).expect("client");
    let client = Client::new(Arc::new(transport));
    let request = StreamRequest::post(
        format!("{url}/v1/chat/completions"),
        vec![
            ("content-type".to_owned(), "application/json".to_owned()),
            ("x-api-key".to_owned(), "secret".to_owned()),
        ],
        json!({ "model": "m", "stream": true }),
    );
    let outcome = client
        .stream_model(
            &request,
            Protocol::ChatCompletions,
            false,
            &SendOptions {
                retry: fast_retry(),
                sse: SseOptions::default(),
                cancel: None,
            },
            &mut |_| false,
        )
        .await
        .expect("streams over the socket");

    assert_eq!(outcome.message.content.as_deref(), Some("你好"));
    assert_eq!(outcome.finish_reason.as_deref(), Some("stop"));

    let (request_line, headers, body) = server.await.expect("server task");
    assert!(request_line.starts_with("POST /v1/chat/completions HTTP/1.1"));
    let header = |name: &str| {
        headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.clone())
    };
    assert_eq!(header("content-type").as_deref(), Some("application/json"));
    assert_eq!(header("x-api-key").as_deref(), Some("secret"));
    assert!(header("x-request-id").is_some(), "每次尝试补一个请求 id");
    assert!(
        header("user-agent").is_some_and(|agent| agent.starts_with("MeowCode/")),
        "网关按 User-Agent 认 agent"
    );
    assert_eq!(
        String::from_utf8(body).expect("utf8"),
        "{\"model\":\"m\",\"stream\":true}"
    );
}

#[tokio::test]
async fn the_reqwest_transport_reports_a_provider_error_over_the_socket() {
    let payload = b"{\"error\":{\"message\":\"bad request\"}}".to_vec();
    let head = format!(
        "HTTP/1.1 400 Bad Request\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        payload.len()
    );
    let (url, server) = spawn_server(head, payload).await;
    let transport = ReqwestTransport::new(None).expect("client");
    let client = Client::new(Arc::new(transport));
    let error = client
        .stream_model(
            &post(&url, json!({ "model": "m" })),
            Protocol::ChatCompletions,
            false,
            &SendOptions {
                retry: fast_retry(),
                sse: SseOptions::default(),
                cancel: None,
            },
            &mut |_| false,
        )
        .await
        .expect_err("provider refused");
    assert_eq!(
        error,
        NetError::Request {
            status: 400,
            body: "{\"error\":{\"message\":\"bad request\"}}".to_owned(),
        }
    );
    server.await.expect("server task");
}

// ---------------------------------------------------------------------------
// 纯函数的小口复查（发送层的判定都已经在 src/net.rs 里逐条验过）
// ---------------------------------------------------------------------------

#[test]
fn the_frame_helpers_agree_with_the_reader() {
    assert_eq!(frame_data("data: {\"a\":1}"), Some("{\"a\":1}"));
    assert_eq!(frame_data("event: x"), None);
    assert!(is_done_frame("[DONE]"));
    assert!(!is_done_frame("[DONE] "));
}

#[test]
fn attempt_headers_are_a_pure_function() {
    let base = vec![("content-type".to_owned(), "application/json".to_owned())];
    let with_id = with_attempt_headers(&base, "abc");
    assert_eq!(with_id.len(), 3);
    assert_eq!(with_id[1], ("x-request-id".to_owned(), "abc".to_owned()));
    assert!(with_id[2].1.starts_with("MeowCode/"));
}

#[test]
fn the_retry_decisions_are_pure() {
    let options = RetryOptions::default();
    assert_eq!(
        meow_providers::net::after_response(&options, 1, 429, Some(1_500)),
        RetryDecision::Retry { delay_ms: 1_500 }
    );
    assert_eq!(
        meow_providers::net::after_response(&options, 3, 500, None),
        RetryDecision::Respond
    );
    assert_eq!(
        meow_providers::net::after_transport_error(&options, 3),
        RetryDecision::Fail
    );
}

#[test]
fn the_replay_dispatch_matches_the_protocol() {
    let chunks = vec![sse(&["{\"type\":\"message_stop\"}"])];
    let outcome = replay_for(Protocol::AnthropicMessages, &chunks, false).expect("anthropic");
    assert!(outcome.message.content.is_none() || outcome.message.content.as_deref() == Some(""));
}

// ---------------------------------------------------------------------------
// 对着 Node 录制的 fixtures 跑一遍（`node scripts/rust-net-contract.mjs record`）
// ---------------------------------------------------------------------------

mod node_fixtures {
    use super::*;
    use meow_providers::anthropic_outbound::{DegradeState, build_request};
    use meow_providers::cache_plan::{
        is_one_shot_request, resolve_cache_plan, without_cache_writes,
    };
    use meow_providers::net::{
        AnthropicDegradeState, AuthFallback, AuthStyle, DegradeMemory, MEOWCODE_USER_AGENT,
        ProxyConfig, ProxyMode, after_response, after_transport_error, build_auth_headers,
        header_value, is_retryable_status, merge_extra_headers, normalize_proxy_url,
        parse_retry_after, resolve_proxy_url, should_bypass_proxy,
    };
    use serde_json::Value;

    const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../fixtures/net");

    fn load_table() -> Vec<Value> {
        let path = format!("{FIXTURES}/cases.json");
        let text = std::fs::read_to_string(&path).unwrap_or_else(|error| {
            panic!("{path} is missing ({error}): run `node scripts/rust-net-contract.mjs write`")
        });
        let table: Value = serde_json::from_str(&text).expect("cases.json must parse");
        table["cases"].as_array().cloned().expect("cases array")
    }

    fn load_recording(name: &str) -> Value {
        let path = format!("{FIXTURES}/node/{name}.json");
        let text = std::fs::read_to_string(&path).unwrap_or_else(|error| {
            panic!("{path} is missing ({error}): run `node scripts/rust-net-contract.mjs record`")
        });
        serde_json::from_str(&text).expect("recording must parse")
    }

    fn headers_of(value: &Value) -> Vec<(String, String)> {
        value
            .as_object()
            .map(|map| {
                map.iter()
                    .map(|(key, value)| {
                        (key.clone(), value.as_str().unwrap_or_default().to_owned())
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    fn auth_style(value: Option<&str>) -> Option<AuthStyle> {
        match value {
            Some("bearer") => Some(AuthStyle::Bearer),
            Some("api-key") => Some(AuthStyle::ApiKey),
            Some("bedrock-api-key") => Some(AuthStyle::BedrockApiKey),
            Some("none") => Some(AuthStyle::None),
            _ => None,
        }
    }

    fn retry_options(case: &Value) -> RetryOptions {
        let options = &case["options"];
        RetryOptions {
            attempts: options["attempts"].as_u64().unwrap_or(3) as u32,
            base_delay_ms: options["baseDelayMs"].as_u64().unwrap_or(600),
            max_delay_ms: options["maxDelayMs"].as_u64().unwrap_or(30_000),
            timeout_ms: options["timeoutMs"].as_u64().unwrap_or(45_000),
        }
    }

    /// 按 Node 的 `fetchWithRetry` 循环推一遍退避时长（用纯函数，不真的等）。
    fn expected_delays(options: &RetryOptions, script: &[Value]) -> Vec<i64> {
        let mut delays = Vec::new();
        for attempt in 1..=options.attempts.max(1) {
            let Some(step) = script.get(attempt as usize - 1) else {
                break;
            };
            let decision = if step.get("throws").is_some() {
                after_transport_error(options, attempt)
            } else {
                let status = step["status"].as_u64().unwrap_or(200) as u16;
                let retry_after = parse_retry_after(step["headers"]["retry-after"].as_str(), 0);
                after_response(options, attempt, status, retry_after)
            };
            match decision {
                RetryDecision::Retry { delay_ms } => delays.push(delay_ms as i64),
                _ => break,
            }
        }
        delays
    }

    /// 一具出站请求体的形状签名（与 `scripts/rust-net-contract.mjs` 的 `signature` 同形）。
    fn signature(body: &Value) -> Value {
        let text = serde_json::to_string(body).unwrap_or_default();
        json!({
            "cacheControl": text.matches("\"cache_control\"").count(),
            "thinking": body.get("thinking").is_some(),
            "contextManagement": body.get("context_management").is_some(),
            "previousResponseId": body.get("previous_response_id").is_some(),
            "store": body.get("store").cloned().unwrap_or(Value::Null),
        })
    }

    /// 降级阶梯的一次推演：每一具请求体 + 「最后是不是不再降级了」。
    struct LadderRun {
        bodies: Vec<Value>,
        /// 失败序列还没用完，但已经没有可降的档了 → Node 会抛 ProviderRequestError。
        stopped_early: bool,
    }

    /// 录制脚本的 `fetch` 桩：按**全局调用序号**取 `failSequence`，
    /// 第 1 次调用先看 `failFirstWith`，用完就回成功流。
    fn stub_status(case: &Value, call_index: usize) -> Option<(u16, String)> {
        if call_index == 0 {
            if let Some(status) = case["failFirstWith"].as_u64() {
                return Some((status as u16, String::new()));
            }
        }
        let failure = case["failSequence"]
            .as_array()
            .and_then(|list| list.get(call_index));
        failure.map(|failure| {
            (
                failure["status"].as_u64().unwrap_or(0) as u16,
                failure["text"].as_str().unwrap_or_default().to_owned(),
            )
        })
    }

    /// `send()` 里的 `fetchWithRetry`：可重试状态码会在**同一具请求体**上重试，
    /// 每一趟都留下一个请求体签名。返回 `(状态码, 失败文本, 是不是成功)`。
    fn send_once(
        case: &Value,
        body: &Value,
        call_index: &mut usize,
        bodies: &mut Vec<Value>,
    ) -> (u16, String, bool) {
        const ATTEMPTS: u32 = 3;
        let mut last = (200u16, String::new(), true);
        for attempt in 1..=ATTEMPTS {
            bodies.push(body.clone());
            let Some((status, text)) = stub_status(case, *call_index) else {
                *call_index += 1;
                return (200, String::new(), true);
            };
            *call_index += 1;
            let ok = (200..300).contains(&status);
            last = (status, text, ok);
            if ok || !meow_providers::net::is_retryable_status(status) || attempt == ATTEMPTS {
                break;
            }
        }
        last
    }

    fn anthropic_run(case: &Value) -> LadderRun {
        let provider = case["provider"].clone();
        let url = provider["baseUrl"].as_str().unwrap_or_default().to_owned();
        let messages = case["messages"].as_array().cloned().unwrap_or_default();
        let tools = case["tools"].as_array().cloned().unwrap_or_default();
        let context_editing = case.get("contextEditing").filter(|value| !value.is_null());
        let provider_key = provider["id"].as_str().unwrap_or_default();

        let base_plan = resolve_cache_plan(&provider, false);
        let plan = if is_one_shot_request(&messages, &tools) {
            without_cache_writes(&base_plan)
        } else {
            base_plan
        };
        let base_state = DegradeState::initial(&provider, &url, context_editing.is_some());
        let mut state = AnthropicDegradeState::initial(
            DegradeMemory::default().anthropic_initial_state(provider_key, base_state),
        );

        let mut bodies = Vec::new();
        let mut call_index = 0usize;
        let mut stopped_early = false;
        // `send(level, withThinking)`：第一具用 `useThinking`，之后用判定给出的 `with_thinking`
        let mut with_thinking = state.use_thinking;
        loop {
            let body = build_request(&meow_providers::anthropic_outbound::Request {
                provider: &provider,
                url: &url,
                messages: &messages,
                tools: &tools,
                tool_choice: None,
                tool_cache_anchor: None,
                prefix_reuse: false,
                context_editing,
                plan: &plan,
                state: state.request_state(with_thinking),
            });
            let (status, text, ok) = send_once(case, &body, &mut call_index, &mut bodies);
            if ok {
                break;
            }
            match anthropic_degrade_step(status, &text, state) {
                Some(resend) => {
                    state = resend.next;
                    with_thinking = resend.with_thinking;
                }
                None => {
                    stopped_early = true;
                    break;
                }
            }
        }
        LadderRun {
            bodies,
            stopped_early,
        }
    }

    fn responses_run(case: &Value) -> LadderRun {
        let provider = case["provider"].clone();
        let messages = case["messages"].as_array().cloned().unwrap_or_default();
        let tools = case["tools"].as_array().cloned().unwrap_or_default();
        let plan = resolve_cache_plan(&provider, false);
        let incremental_active = provider.get("incremental").is_some_and(Value::is_object);

        let build = |force_full: bool| {
            meow_providers::responses::build_body_with(
                &provider,
                &messages,
                &tools,
                None,
                plan.retention,
                force_full,
            )
        };

        let mut bodies = Vec::new();
        let mut call_index = 0usize;
        let mut stopped_early = false;
        let first = build(false);
        let (status, _text, ok) = send_once(case, &first, &mut call_index, &mut bodies);
        if !ok {
            if responses_should_resend_full(status, incremental_active) {
                let full = build(true);
                let (_, _, ok) = send_once(case, &full, &mut call_index, &mut bodies);
                if !ok {
                    stopped_early = true;
                }
            } else {
                stopped_early = true;
            }
        }
        LadderRun {
            bodies,
            stopped_early,
        }
    }

    async fn check_fetch(case: &Value, recording: &Value) -> Vec<String> {
        let mut failures = Vec::new();
        let options = retry_options(case);
        let script = case["script"].as_array().cloned().unwrap_or_default();
        let base_headers = headers_of(&case["headers"]);
        let supplied_request_id = header_value(&base_headers, "x-request-id").map(str::to_owned);

        let replies: Vec<Reply> = script
            .iter()
            .map(|step| match step.get("throws").and_then(Value::as_str) {
                Some(message) => Reply::Fail(message.to_owned()),
                None => Reply::Response {
                    status: step["status"].as_u64().unwrap_or(200) as u16,
                    headers: headers_of(&step["headers"]),
                    chunks: Vec::new(),
                },
            })
            .collect();
        let transport = StubTransport::new(replies);
        let client = counting_client(transport.clone());
        let request = HttpRequest {
            method: "POST".to_owned(),
            url: "https://api.example.com/v1/chat/completions".to_owned(),
            headers: {
                let mut headers = vec![("content-type".to_owned(), "application/json".to_owned())];
                headers.extend(base_headers);
                headers
            },
            body: b"{}".to_vec(),
        };

        let outcome = client.fetch_with_retry(&request, &options, None).await;
        let calls = transport.calls();

        let expected_calls = recording["calls"].as_array().cloned().unwrap_or_default();
        if calls.len() != expected_calls.len() {
            failures.push(format!(
                "attempt count differs: Node {} vs Rust {}",
                expected_calls.len(),
                calls.len()
            ));
        }
        for (index, (call, expected)) in calls.iter().zip(expected_calls.iter()).enumerate() {
            let actual_id = header_value(&call.headers, "x-request-id").map(str::to_owned);
            let actual_agent = header_value(&call.headers, "user-agent").map(str::to_owned);
            let expected_agent = expected["userAgent"].as_str();
            if actual_agent.as_deref() != expected_agent {
                failures.push(format!(
                    "attempt {index} user-agent differs: Node {expected_agent:?} vs Rust {actual_agent:?}"
                ));
            }
            match &supplied_request_id {
                // 用户显式配了同名头：必须原样保留
                Some(supplied) => {
                    if actual_id.as_deref() != Some(supplied.as_str()) {
                        failures.push(format!(
                            "attempt {index} request id should stay {supplied:?}, got {actual_id:?}"
                        ));
                    }
                }
                None => {
                    if actual_id.is_none() {
                        failures.push(format!("attempt {index} is missing x-request-id"));
                    }
                    if actual_agent.as_deref() != Some(MEOWCODE_USER_AGENT) {
                        failures.push(format!(
                            "attempt {index} should carry the MeowCode user-agent"
                        ));
                    }
                }
            }
        }

        let ids: std::collections::BTreeSet<String> = calls
            .iter()
            .filter_map(|call| header_value(&call.headers, "x-request-id").map(str::to_owned))
            .collect();
        let expected_distinct = recording["distinctRequestIds"].as_u64().unwrap_or(0);
        if ids.len() as u64 != expected_distinct {
            failures.push(format!(
                "distinct request ids differ: Node {expected_distinct} vs Rust {}",
                ids.len()
            ));
        }

        let expected_delay_list: Vec<i64> = recording["delays"]
            .as_array()
            .map(|list| list.iter().filter_map(Value::as_i64).collect())
            .unwrap_or_default();
        let actual_delays = expected_delays(&options, &script);
        if actual_delays != expected_delay_list {
            failures.push(format!(
                "retry delays differ: Node {expected_delay_list:?} vs Rust {actual_delays:?}"
            ));
        }

        match (outcome, recording["error"].as_str()) {
            (Ok(response), None) => {
                let expected_status = recording["result"]["status"].as_u64().unwrap_or(0) as u16;
                if response.status != expected_status {
                    failures.push(format!(
                        "final status differs: Node {expected_status} vs Rust {}",
                        response.status
                    ));
                }
            }
            (Err(error), Some(expected)) => {
                if error.to_string() != expected {
                    failures.push(format!(
                        "final error differs: Node {expected:?} vs Rust {:?}",
                        error.to_string()
                    ));
                }
            }
            (Ok(response), Some(expected)) => failures.push(format!(
                "Node threw {expected:?}, Rust returned status {}",
                response.status
            )),
            (Err(error), None) => failures.push(format!(
                "Node returned a response, Rust failed with {error}"
            )),
        }
        failures
    }

    #[tokio::test]
    async fn the_net_layer_matches_the_node_recordings() {
        let cases = load_table();
        assert!(cases.len() >= 100, "the case table looks truncated");
        let mut failures: Vec<String> = Vec::new();

        for case in &cases {
            let name = case["name"].as_str().expect("case name");
            let kind = case["kind"].as_str().expect("case kind");
            let recording = load_recording(name);
            let mut case_failures: Vec<String> = Vec::new();

            match kind {
                "auth" => {
                    let api_key = case.get("apiKey").and_then(Value::as_str);
                    let style = auth_style(case.get("authStyle").and_then(Value::as_str));
                    let fallback = match case["fallback"].as_str() {
                        Some("bearer") => AuthFallback::Bearer,
                        _ => AuthFallback::XApiKey,
                    };
                    let actual = build_auth_headers(api_key, style, fallback);
                    let expected = headers_of(&recording["headers"]);
                    if actual != expected {
                        case_failures.push(format!(
                            "auth headers differ: Node {expected:?} vs Rust {actual:?}"
                        ));
                    }
                }
                "merge" => {
                    let base = headers_of(&case["base"]);
                    let extra = case.get("extra").map(headers_of);
                    let actual = merge_extra_headers(&base, extra.as_ref());
                    let expected = headers_of(&recording["headers"]);
                    if actual != expected {
                        case_failures.push(format!(
                            "merged headers differ: Node {expected:?} vs Rust {actual:?}"
                        ));
                    }
                }
                "retryable" => {
                    let status = case["status"].as_u64().unwrap_or(0) as u16;
                    let actual = is_retryable_status(status);
                    let expected = recording["retryable"].as_bool().unwrap_or(false);
                    if actual != expected {
                        case_failures.push(format!(
                            "retryable({status}) differs: Node {expected} vs Rust {actual}"
                        ));
                    }
                }
                "retryAfter" => {
                    let value = case.get("value").and_then(Value::as_str);
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_or(0, |elapsed| elapsed.as_millis() as i64);
                    let actual = parse_retry_after(value, now);
                    if case["legacyDateParse"].as_bool() == Some(true) {
                        // 已知偏差：V8 的 legacy Date.parse 认得这种写法（还按本地时区算），
                        // Rust 只实现 HTTP-date 的三种写法 + 时区缩写 + 数字偏移。
                        if actual.is_some() {
                            case_failures.push(format!(
                                "parseRetryAfter({value:?}) should stay unparsed (known deviation)"
                            ));
                        }
                    } else {
                        let expected = recording["ms"].as_i64();
                        if actual != expected {
                            case_failures.push(format!(
                                "parseRetryAfter({value:?}) differs: Node {expected:?} vs Rust {actual:?}"
                            ));
                        }
                    }
                }
                "proxyNormalize" => {
                    let raw = case["raw"].as_str().unwrap_or_default();
                    let actual = normalize_proxy_url(raw);
                    let expected = recording["url"].as_str();
                    if actual.as_deref() != expected {
                        case_failures.push(format!(
                            "normalizeProxyUrl({raw:?}) differs: Node {expected:?} vs Rust {actual:?}"
                        ));
                    }
                }
                "proxyBypass" => {
                    let target = case["target"].as_str().unwrap_or_default();
                    let no_proxy = case["noProxy"].as_str().unwrap_or_default();
                    let actual = should_bypass_proxy(target, no_proxy);
                    let expected = recording["bypass"].as_bool().unwrap_or(false);
                    if actual != expected {
                        case_failures.push(format!(
                            "shouldBypassProxy({target:?}, {no_proxy:?}) differs: Node {expected} vs Rust {actual}"
                        ));
                    }
                }
                "proxyResolve" => {
                    let config = ProxyConfig {
                        mode: match case["config"]["mode"].as_str() {
                            Some("manual") => ProxyMode::Manual,
                            Some("system") => ProxyMode::System,
                            _ => ProxyMode::Direct,
                        },
                        url: case["config"]["url"]
                            .as_str()
                            .unwrap_or_default()
                            .to_owned(),
                    };
                    let env = case["env"].clone();
                    let lookup =
                        |key: &str| env.get(key).and_then(Value::as_str).map(str::to_owned);
                    let target = case.get("target").and_then(Value::as_str);
                    let actual = resolve_proxy_url(&config, &lookup, target);
                    let expected = recording["url"].as_str();
                    if actual.as_deref() != expected {
                        case_failures.push(format!(
                            "resolveProxyUrl differs: Node {expected:?} vs Rust {actual:?}"
                        ));
                    }
                }
                "fetch" => case_failures.extend(check_fetch(case, &recording).await),
                "ladder" => {
                    let protocol = case["protocol"].as_str().unwrap_or_default();
                    let run = if protocol == "anthropic-messages" {
                        anthropic_run(case)
                    } else {
                        responses_run(case)
                    };
                    let actual: Vec<Value> = run.bodies.iter().map(signature).collect();
                    let expected = recording["requests"]
                        .as_array()
                        .cloned()
                        .unwrap_or_default();
                    if actual != expected {
                        case_failures.push(format!(
                            "request shapes differ:\n  Node: {}\n  Rust: {}",
                            serde_json::to_string(&expected).unwrap_or_default(),
                            serde_json::to_string(&actual).unwrap_or_default()
                        ));
                    }
                    let node_threw = recording["error"].is_string();
                    if node_threw != run.stopped_early {
                        case_failures.push(format!(
                            "final outcome differs: Node threw={node_threw}, Rust stopped={}",
                            run.stopped_early
                        ));
                    }
                }
                other => case_failures.push(format!("unknown case kind: {other}")),
            }

            if !case_failures.is_empty() {
                failures.push(format!("{name}:\n  {}", case_failures.join("\n  ")));
            }
        }

        assert!(
            failures.is_empty(),
            "{} of {} cases differ:\n{}",
            failures.len(),
            cases.len(),
            failures.join("\n\n")
        );
    }
}
