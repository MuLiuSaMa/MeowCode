//! 诊断写入侧的端到端契约：桩 provider 回合 → `TraceRing` / 三条 `/diagnostics/*` 路由。
//!
//! 比什么：
//! - 回合/模型/工具三层 span 的字段与 Node `trace.ts` 的 `TraceSpan` 同形
//!   （`traceId`、`kind`、`name`、起止、`status`、`attributes`）；
//! - `summary` 按 kind 分桶的计数随 span 入环更新；
//! - 提示词轨迹每请求一条：`segments`（baseline / instructions / segment[i]）、
//!   `tools` 的长度摘要、`diff` 从第二条起非空、`roundId` 与 `usage` 事件一致；
//! - 三条 HTTP 路由读到的就是这一份缓冲。
//!
//! 不重录 Node fixture：字段与路由形状已由 `tests/diagnostics.rs` 对着 Node 响应钉住，
//! 这里只验证「写入侧真的把回合变成了条目」。

use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use futures_util::stream;
use http_body_util::BodyExt;
use meow_core::diagnostics::{TraceRing, TraceSpanKind, TraceSpanStatus};
use meow_core::turn::TurnPlan;
use meow_providers::net::{
    ByteStream, Client, HttpRequest, HttpResponse, Transport, TransportError,
};
use meow_server::events::EventHub;
use meow_server::routes_diagnostics::{self, Diagnostics};
use meow_server::turn_host::{HostSession, ServerTurnHost};
use meow_session::CreateOptions;
use serde_json::{Value, json};
use tower::ServiceExt;

const TRACE_ID: &str = "trace-diagnostics-contract";

// ---------------------------------------------------------------------------
// 桩传输：两轮 OpenAI Chat Completions（工具调用 → 文本）
// ---------------------------------------------------------------------------

struct ReplayTransport {
    rounds: Vec<Vec<Value>>,
    next: AtomicUsize,
    requests: Mutex<Vec<String>>,
}

impl ReplayTransport {
    fn new(rounds: Vec<Vec<Value>>) -> Self {
        Self {
            rounds,
            next: AtomicUsize::new(0),
            requests: Mutex::new(Vec::new()),
        }
    }
}

fn sse_bytes(frames: &[Value]) -> Vec<u8> {
    let mut text = String::new();
    for frame in frames {
        text.push_str("data: ");
        text.push_str(&frame.to_string());
        text.push_str("\n\n");
    }
    text.push_str("data: [DONE]\n\n");
    text.into_bytes()
}

impl Transport for ReplayTransport {
    fn send<'a>(
        &'a self,
        request: HttpRequest,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<HttpResponse, TransportError>> + Send + 'a>>
    {
        let index = self.next.fetch_add(1, Ordering::SeqCst);
        self.requests
            .lock()
            .expect("requests mutex")
            .push(String::from_utf8_lossy(&request.body).into_owned());
        let frames = self
            .rounds
            .get(index)
            .cloned()
            .unwrap_or_else(|| self.rounds.last().cloned().unwrap_or_default());
        let bytes = sse_bytes(&frames);
        let body: ByteStream = Box::pin(stream::once(async move { Ok(bytes) }));
        Box::pin(async move {
            Ok(HttpResponse {
                status: 200,
                headers: Vec::new(),
                body,
            })
        })
    }
}

// ---------------------------------------------------------------------------
// 场景装配
// ---------------------------------------------------------------------------

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "meow-diagnostics-contract-{}-{name}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn provider() -> Value {
    json!({
        "id": "p",
        "name": "P",
        "protocol": "openai-chat-completions",
        "baseUrl": "http://localhost/v1",
        "apiKey": "test-key",
        "model": "m",
        "contextWindow": 128000,
        "maxTokens": 4096
    })
}

fn system_messages() -> Vec<Value> {
    vec![
        json!({"role": "system", "content": "You are a diagnostics test."}),
        json!({
            "role": "system",
            "content": format!(
                "{} write tests",
                meow_prompt::instructions::INSTRUCTIONS_PREFIX
            )
        }),
        json!({"role": "system", "content": "Working rules beyond the baseline: be terse."}),
    ]
}

fn tool_catalog() -> Vec<Value> {
    meow_tools::tool_definitions()
        .as_array()
        .cloned()
        .unwrap_or_default()
}

fn session_for(root: &Path, workspace: &Path) -> HostSession {
    let sessions = root.join("sessions");
    std::fs::create_dir_all(&sessions).expect("create sessions dir");
    HostSession::create_with(
        sessions.join("turn.jsonl"),
        workspace.to_str().expect("workspace path is UTF-8"),
        &CreateOptions {
            trace_id: Some(TRACE_ID.to_owned()),
            ..CreateOptions::default()
        },
        meow_session::StoreEnv::default(),
    )
    .expect("create session")
}

fn published(hub: &EventHub) -> Vec<Value> {
    let subscription = hub.subscribe();
    subscription
        .replay
        .iter()
        .map(|frame| {
            let text = frame.frame.as_ref();
            let data = text
                .lines()
                .nth(1)
                .expect("frame has a data line")
                .strip_prefix("data: ")
                .expect("frame data prefix");
            serde_json::from_str(data).expect("frame payload is JSON")
        })
        .collect()
}

async fn get(ring: &Arc<TraceRing>, uri: &str) -> (StatusCode, String) {
    let app: Router = routes_diagnostics::router::<Diagnostics>().with_state(Diagnostics::new(
        ring.clone(),
        "D:\\logs",
        "D:\\logs\\agent-2026-12-11.jsonl",
    ));
    let response = app
        .oneshot(
            Request::builder()
                .uri(uri)
                .body(Body::empty())
                .expect("valid request"),
        )
        .await
        .expect("router responds");
    let status = response.status();
    let body = response
        .into_body()
        .collect()
        .await
        .expect("body collects")
        .to_bytes();
    (
        status,
        String::from_utf8(body.to_vec()).expect("utf-8 body"),
    )
}

// ---------------------------------------------------------------------------
// 端到端
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_stub_turn_writes_trace_spans_summary_and_prompt_trajectory() {
    let root = temp_dir("round");
    let workspace = root.join("workspace");
    std::fs::create_dir_all(&workspace).expect("create workspace");
    std::fs::write(workspace.join("hello.txt"), "hello diagnostics\n").expect("write fixture");

    let mut session = session_for(&root, &workspace);
    let session_id = session.id().expect("session id");

    let transport = Arc::new(ReplayTransport::new(vec![
        vec![
            json!({"choices": [{"delta": {"tool_calls": [{
                "index": 0,
                "id": "call_read",
                "type": "function",
                "function": {"name": "read_file", "arguments": "{\"path\":\"hello.txt\"}"}
            }]}}]}),
            json!({
                "choices": [{"delta": {}, "finish_reason": "tool_calls"}],
                "usage": {"prompt_tokens": 20, "completion_tokens": 6, "total_tokens": 26}
            }),
        ],
        vec![
            json!({"choices": [{"delta": {"role": "assistant", "content": "Done."}}]}),
            json!({
                "choices": [{"delta": {}, "finish_reason": "stop"}],
                "usage": {"prompt_tokens": 40, "completion_tokens": 2, "total_tokens": 42}
            }),
        ],
    ]));
    let client = Client::with_request_ids(transport.clone(), Arc::new(|| "req-diag".to_owned()));

    let hub = Arc::new(EventHub::new());
    let ring = Arc::new(TraceRing::new());
    let mut host = ServerTurnHost::with_client(hub.clone(), client).with_diagnostics(ring.clone());

    let plan = TurnPlan {
        session_id: session_id.clone(),
        turn_id: "turn-diag".to_owned(),
        queue_id: None,
        text: "read the fixture".to_owned(),
        provider: provider(),
        messages: system_messages(),
        tools: tool_catalog(),
        approval_mode: "auto".to_owned(),
        workspace: Some(workspace.to_string_lossy().into_owned()),
        images: Vec::new(),
        documents: Vec::new(),
    };
    let runner = host.runner(&workspace, "auto");
    let outcome = session.run_turn(&mut host, &runner, &plan).await;
    assert_eq!(outcome.status, "completed", "{:?}", outcome.error);
    assert_eq!(outcome.tool_calls, 1);
    session.close().expect("close session");

    assert_eq!(transport.requests.lock().expect("requests").len(), 2);

    // ---- span：turn / llm / tool 三层 ----
    assert_eq!(ring.trace_id().as_deref(), Some(TRACE_ID));
    assert_eq!(
        ring.current_session_id().as_deref(),
        Some(session_id.as_str())
    );
    let spans = ring.list_spans(100);
    assert!(
        spans.len() >= 4,
        "expected turn + 2 llm + tool, got {spans:?}"
    );
    assert!(
        spans
            .iter()
            .all(|span| span.trace_id == TRACE_ID && span.ended_at >= span.started_at)
    );
    assert!(
        spans
            .iter()
            .all(|span| span.duration_ms == span.ended_at - span.started_at)
    );

    let tools: Vec<_> = spans
        .iter()
        .filter(|span| span.kind == TraceSpanKind::Tool)
        .collect();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].name, "read_file");
    assert_eq!(tools[0].status, TraceSpanStatus::Ok);
    assert_eq!(
        tools[0]
            .attributes
            .as_ref()
            .and_then(|attributes| attributes.get("callId"))
            .and_then(|value| value.as_string())
            .and_then(|text| text.to_utf8())
            .as_deref(),
        Some("call_read")
    );
    assert_eq!(
        tools[0]
            .attributes
            .as_ref()
            .and_then(|attributes| attributes.get("parallel")),
        Some(&meow_session::json::JsValue::Bool(true))
    );

    let llms: Vec<_> = spans
        .iter()
        .filter(|span| span.kind == TraceSpanKind::Llm)
        .collect();
    assert_eq!(llms.len(), 2, "每轮模型调用一条");
    for llm in &llms {
        assert_eq!(llm.name, "m");
        assert_eq!(llm.status, TraceSpanStatus::Ok);
        let attributes = llm.attributes.as_ref().expect("llm attributes");
        assert!(attributes.has("provider"));
        assert!(attributes.has("protocol"));
        assert!(attributes.has("messages"));
        assert!(attributes.has("tools"));
    }
    assert_eq!(
        llms[0]
            .attributes
            .as_ref()
            .and_then(|attributes| attributes.get("inputTokens"))
            .and_then(|value| match value {
                meow_session::json::JsValue::Number(number) => Some(*number),
                _ => None,
            }),
        Some(20.0)
    );
    assert_eq!(
        llms[1]
            .attributes
            .as_ref()
            .and_then(|attributes| attributes.get("inputTokens"))
            .and_then(|value| match value {
                meow_session::json::JsValue::Number(number) => Some(*number),
                _ => None,
            }),
        Some(40.0)
    );

    let turn = spans
        .iter()
        .find(|span| span.kind == TraceSpanKind::Turn)
        .expect("turn span");
    assert_eq!(turn.name, "prompt");
    assert_eq!(turn.status, TraceSpanStatus::Ok);
    let attributes = turn.attributes.as_ref().expect("turn attributes");
    for key in ["provider", "model", "approvalMode", "files"] {
        assert!(attributes.has(key), "turn attributes miss {key}");
    }

    // ---- summary：按 kind 分桶，聚合全量 ----
    let summary = ring.summary();
    assert_eq!(summary.total, spans.len());
    assert_eq!(summary.errors, 0);
    assert_eq!(summary.aborted, 0);
    let kind_count = |kind: TraceSpanKind| {
        summary
            .by_kind
            .iter()
            .find(|(entry, _)| *entry == kind)
            .map(|(_, count)| *count)
            .unwrap_or(0)
    };
    assert_eq!(kind_count(TraceSpanKind::Turn), 1);
    assert_eq!(kind_count(TraceSpanKind::Llm), 2);
    assert_eq!(kind_count(TraceSpanKind::Tool), 1);

    // ---- 提示词轨迹：每请求一条，segments / tools / diff ----
    let prompt = ring.list_prompt(20);
    assert_eq!(prompt.len(), 2);
    assert_eq!(prompt[0].session_id, session_id);
    assert_eq!(prompt[0].turn_id.as_deref(), Some("turn-diag"));
    assert_eq!(prompt[0].provider_id, "p");
    assert_eq!(prompt[0].model, "m");
    assert_eq!(prompt[0].protocol, "openai-chat-completions");
    assert_eq!(prompt[0].segments.len(), 3);
    assert_eq!(prompt[0].segments[0].label, "baseline");
    assert_eq!(prompt[0].segments[1].label, "instructions");
    assert_eq!(prompt[0].segments[2].label, "segment[0]");
    assert_eq!(
        prompt[0].segments[0].length,
        "You are a diagnostics test.".len()
    );
    assert!(prompt[0].prompt_version.instructions.is_some());
    assert_eq!(prompt[0].prompt_version.segments.len(), 1);
    assert!(
        prompt[0]
            .tools
            .iter()
            .any(|tool| tool.name == "read_file" && tool.schema_length > 0)
    );
    assert!(prompt[0].diff.is_none());
    assert!(prompt[1].diff.is_some(), "第二条起带与上一条的 diff");

    // `roundId` 与 core 真正发请求时用的尝试 id（`usage.roundId`）一致。
    let events = published(&hub);
    let usage_rounds: Vec<&str> = events
        .iter()
        .filter(|event| event["type"] == "usage" && event["final"] == Value::Bool(true))
        .filter_map(|event| event["roundId"].as_str())
        .collect();
    let entry_rounds: Vec<&str> = prompt.iter().map(|entry| entry.round_id.as_str()).collect();
    assert_eq!(entry_rounds, usage_rounds);

    // ---- 三条路由读到同一份缓冲 ----
    let (status, body) = get(&ring, "/diagnostics/traces?limit=100").await;
    assert_eq!(status, StatusCode::OK);
    let traces: Value = serde_json::from_str(&body).expect("traces JSON");
    assert_eq!(traces["traceId"], TRACE_ID);
    let routed_spans = traces["spans"].as_array().expect("spans array");
    assert_eq!(routed_spans.len(), spans.len());
    assert!(
        routed_spans
            .iter()
            .any(|span| span["kind"] == "tool" && span["name"] == "read_file")
    );

    let (status, body) = get(&ring, "/diagnostics/summary").await;
    assert_eq!(status, StatusCode::OK);
    let summary_body: Value = serde_json::from_str(&body).expect("summary JSON");
    assert_eq!(summary_body["traceId"], TRACE_ID);
    assert_eq!(summary_body["summary"]["total"], spans.len());
    assert_eq!(summary_body["summary"]["byKind"]["tool"], 1);
    assert_eq!(summary_body["summary"]["byKind"]["llm"], 2);
    assert_eq!(summary_body["summary"]["byKind"]["turn"], 1);
    assert_eq!(
        summary_body["spans"]
            .as_array()
            .expect("summary spans")
            .len(),
        spans.len()
    );

    let (status, body) = get(&ring, "/diagnostics/prompt?limit=20").await;
    assert_eq!(status, StatusCode::OK);
    let prompt_body: Value = serde_json::from_str(&body).expect("prompt JSON");
    assert_eq!(prompt_body["traceId"], TRACE_ID);
    let entries = prompt_body["entries"]
        .as_array()
        .expect("prompt entries array");
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0]["sessionId"], session_id.as_str());
    assert_eq!(entries[0]["segments"][0]["label"], "baseline");
    assert_eq!(entries[0]["segments"][1]["label"], "instructions");
    assert!(entries[0]["diff"].is_null());
    assert!(entries[1]["diff"].is_object());
    assert!(
        entries[0]["tools"]
            .as_array()
            .expect("tools array")
            .iter()
            .any(|tool| tool["name"] == "read_file")
    );
}
