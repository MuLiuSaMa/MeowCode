//! 宿主端到端：桩 provider 流 → `run_turn` → EventHub 帧 + 会话文件。
//!
//! 比什么：
//! - **广播帧**：EventHub 重放缓冲里的每条帧（`id: <seq>` + `data: {...}`）按顺序解析，
//!   `type` 序列、`sessionId`、`seq`、工具输出、最终用量、`turn_complete` 的汇总；
//! - **会话文件**：条目类型顺序、`parentId` 链、`turn_start` / `tool_call_started` /
//!   `usage` / `turn_end` 的字段形状，以及 partial 检查点在回合结束后被清掉。
//!
//! 不比什么（都由 `meow-core/tests/turn_contract.rs` 对着 Node 录制逐字节钉住）：
//! 事件与请求体的字节级键序、脚本化时钟的精确取值。
//!
//! 桩传输的形状来自 `fixtures/turn/cases.json` 的 OpenAI Chat Completions 帧，但不重录
//! `fixtures/turn/`：这里只关心宿主把 core 的输出接去了哪里。

use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use futures_util::stream;
use meow_core::turn::TurnPlan;
use meow_providers::net::{
    ByteStream, Client, HttpRequest, HttpResponse, Transport, TransportError,
};
use meow_server::events::EventHub;
use meow_server::turn_host::{HostSession, ServerTurnHost, TurnClock};
use meow_session::env::format_iso_millis;
use meow_session::{Clock, CreateOptions, IdSource, StoreEnv};
use serde_json::{Value, json};

// ---------------------------------------------------------------------------
// 桩：传输 / id / 时钟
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

    fn requests(&self) -> Vec<String> {
        self.requests.lock().expect("requests mutex").clone()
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
        let body = String::from_utf8_lossy(&request.body).into_owned();
        self.requests.lock().expect("requests mutex").push(body);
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

/// 递增 id：`round-0001` 这种便于在事件 / 条目里认出来源。
struct CounterIds {
    prefix: &'static str,
    next: AtomicU64,
}

impl CounterIds {
    fn new(prefix: &'static str) -> Self {
        Self {
            prefix,
            next: AtomicU64::new(0),
        }
    }
}

impl IdSource for CounterIds {
    fn next_uuid(&mut self) -> String {
        let value = self.next.fetch_add(1, Ordering::SeqCst) + 1;
        format!("{}-{value:04}", self.prefix)
    }
}

/// 共享的脚本时钟：条目时间戳与回合计时取同一个毫秒序列，每次调用前进 1 秒。
#[derive(Clone)]
struct ScriptedClock {
    millis: Arc<AtomicI64>,
}

impl ScriptedClock {
    fn new() -> Self {
        Self {
            millis: Arc::new(AtomicI64::new(1_767_225_600_000)),
        }
    }

    fn next(&self) -> i64 {
        self.millis.fetch_add(1000, Ordering::SeqCst)
    }
}

impl Clock for ScriptedClock {
    fn now_iso(&mut self) -> String {
        format_iso_millis(self.next())
    }
}

impl TurnClock for ScriptedClock {
    fn now_ms(&self) -> f64 {
        self.next() as f64
    }

    fn now_iso(&mut self) -> String {
        format_iso_millis(self.next())
    }
}

// ---------------------------------------------------------------------------
// 场景装配
// ---------------------------------------------------------------------------

fn temp_dir(name: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("meow-turn-host-e2e-{}-{name}", std::process::id()));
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

fn session_for(root: &Path, workspace: &Path, clock: ScriptedClock) -> HostSession {
    let path = root.join("sessions").join("turn.jsonl");
    let mut session = HostSession::create_with(
        &path,
        workspace.to_str().expect("workspace path is UTF-8"),
        &CreateOptions::default(),
        StoreEnv::new(Box::new(CounterIds::new("entry")), Box::new(clock)),
    )
    .expect("create session");
    session
        .store_mut()
        .append_title("Host turn")
        .expect("append title");
    session
}

fn read_entries(path: &Path) -> Vec<Value> {
    std::fs::read_to_string(path)
        .expect("read session file")
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).expect("session line is JSON"))
        .collect()
}

fn assert_parent_chain(entries: &[Value]) {
    let mut parent = Value::Null;
    for entry in &entries[1..] {
        assert_eq!(
            entry["parentId"], parent,
            "entry {} does not chain to the previous id",
            entry["type"]
        );
        parent = entry["id"].clone();
    }
}

/// 从 EventHub 的重放缓冲取出所有帧：校验 `id: <seq>` 与载荷里的 `seq` 一致。
fn published(hub: &EventHub) -> Vec<Value> {
    let subscription = hub.subscribe();
    subscription
        .replay
        .iter()
        .map(|frame| {
            let text = frame.frame.as_ref();
            let mut lines = text.lines();
            let id_line = lines.next().expect("frame has an id line");
            let data_line = lines.next().expect("frame has a data line");
            assert_eq!(id_line, format!("id: {}", frame.seq));
            let payload = data_line.strip_prefix("data: ").expect("frame data prefix");
            let value: Value = serde_json::from_str(payload).expect("frame payload is JSON");
            assert_eq!(value["seq"], Value::from(frame.seq));
            value
        })
        .collect()
}

fn field_types(events: &[Value]) -> Vec<&str> {
    events
        .iter()
        .map(|event| event["type"].as_str().expect("event type"))
        .collect()
}

// ---------------------------------------------------------------------------
// text 回合
// ---------------------------------------------------------------------------

#[tokio::test]
async fn text_turn_broadcasts_frames_and_persists_the_session() {
    let root = temp_dir("text");
    let workspace = root.join("workspace");
    std::fs::create_dir_all(&workspace).expect("create workspace");

    let clock = ScriptedClock::new();
    let mut session = session_for(&root, &workspace, clock.clone());
    let session_id = session.id().expect("session id");
    let session_path = session.store().file_path().to_path_buf();

    let hub = Arc::new(EventHub::new());
    let transport = Arc::new(ReplayTransport::new(vec![vec![
        json!({"choices": [{"delta": {"role": "assistant", "content": "Hello"}}]}),
        json!({"choices": [{"delta": {"role": "assistant", "content": "!"}}]}),
        json!({
            "choices": [{"delta": {}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 30, "completion_tokens": 2, "total_tokens": 32}
        }),
    ]]));
    let client =
        Client::with_request_ids(transport.clone(), Arc::new(|| "req-host-test".to_owned()));
    let mut host = ServerTurnHost::with_client(hub.clone(), client)
        .with_clock(Box::new(clock))
        .with_ids(Box::new(CounterIds::new("round")))
        .with_trace_id("trace-host-test");

    let plan = TurnPlan {
        session_id: session_id.clone(),
        turn_id: "turn-text".to_owned(),
        queue_id: None,
        text: "say hi".to_owned(),
        provider: provider(),
        messages: vec![json!({"role": "system", "content": "You are a test."})],
        tools: Vec::new(),
        approval_mode: "auto".to_owned(),
        workspace: Some(workspace.to_string_lossy().into_owned()),
        images: Vec::new(),
        documents: Vec::new(),
    };
    let runner = host.runner(&workspace, "auto");
    let outcome = session.run_turn(&mut host, &runner, &plan).await;
    assert_eq!(outcome.status, "completed");
    assert_eq!(outcome.error, None);
    assert_eq!(outcome.tool_calls, 0);
    session.close().expect("close session");

    // ---- 广播帧 ----
    let events = published(&hub);
    assert_eq!(
        field_types(&events),
        [
            "message_start",
            "checkpoint_created",
            "assistant_delta",
            "assistant_delta",
            "usage",
            "usage",
            "message_complete",
            "turn_complete",
        ]
    );
    for event in &events {
        assert_eq!(event["sessionId"], session_id.as_str());
        assert_eq!(event["traceId"], "trace-host-test");
    }
    assert_eq!(events[0]["text"], "say hi");
    let deltas: Vec<&str> = events[2..4]
        .iter()
        .map(|event| event["delta"].as_str().expect("delta"))
        .collect();
    assert_eq!(deltas, ["Hello", "!"]);
    assert_eq!(events[4]["roundId"], "round-0001");
    assert_eq!(events[4]["source"], "chat");
    assert_eq!(events[4]["inputTokens"], 30);
    assert_eq!(events[4]["uncachedInputTokens"], 30);
    assert_eq!(events[4]["outputTokens"], 2);
    assert!(events[4].get("final").is_none());
    assert_eq!(events[5]["final"], true);
    assert_eq!(events[5]["model"], "m");
    assert_eq!(events[5]["cacheState"], "unknown");
    assert_eq!(events[5]["cacheReason"], "not_reported");
    assert_eq!(events[6]["text"], "Hello!");

    let complete = &events[7];
    assert_eq!(complete["status"], "completed");
    assert_eq!(complete["turnId"], "turn-text");
    assert_eq!(complete["turnUsage"]["inputTokens"], 30);
    assert_eq!(complete["turnUsage"]["outputTokens"], 2);
    assert_eq!(complete["turnUsage"]["totalTokens"], 32);
    assert_eq!(complete["canRewind"], false);
    assert!(
        complete["endedAt"]
            .as_str()
            .is_some_and(|value| value.ends_with('Z')),
        "endedAt is an ISO timestamp"
    );

    // ---- 会话文件 ----
    let entries = read_entries(&session_path);
    assert_eq!(
        entries
            .iter()
            .map(|entry| entry["type"].as_str().unwrap())
            .collect::<Vec<_>>(),
        [
            "session",
            "title",
            "checkpoint",
            "turn_start",
            "message",
            "message",
            "usage",
            "metrics",
            "turn_end",
        ]
    );
    assert_parent_chain(&entries);
    assert_eq!(entries[0]["id"], session_id.as_str());

    let checkpoint = &entries[2];
    assert_eq!(checkpoint["auto"], true);
    assert_eq!(checkpoint["turnId"], "turn-text");
    assert_eq!(checkpoint["label"], "say hi");
    assert_eq!(checkpoint["fileChanges"], json!([]));
    assert_eq!(events[1]["checkpointId"], checkpoint["id"]);

    let turn_start = &entries[3];
    assert_eq!(turn_start["turnId"], "turn-text");
    assert_eq!(turn_start["text"], "say hi");
    assert_eq!(turn_start["providerId"], "p");
    assert_eq!(turn_start["model"], "m");
    assert_eq!(turn_start["approvalMode"], "auto");

    assert_eq!(
        entries[4]["message"],
        json!({"role": "user", "content": "say hi"})
    );
    assert_eq!(
        entries[5]["message"],
        json!({"role": "assistant", "content": "Hello!"})
    );

    let usage = &entries[6];
    assert_eq!(usage["roundId"], "round-0001");
    assert_eq!(usage["turnId"], "turn-text");
    assert_eq!(usage["providerId"], "p");
    assert_eq!(usage["model"], "m");
    assert_eq!(usage["source"], "chat");
    assert_eq!(usage["inputTokens"], 30);
    assert_eq!(usage["uncachedInputTokens"], 30);
    assert_eq!(usage["outputTokens"], 2);
    assert!(
        usage["tokensPerSecond"]
            .as_f64()
            .is_some_and(|speed| speed > 0.0)
    );

    assert_eq!(entries[7]["turnId"], "turn-text");
    assert_eq!(entries[7]["status"], "completed");
    assert!(
        entries[7]["responseMs"]
            .as_f64()
            .is_some_and(|ms| ms >= 0.0)
    );
    assert_eq!(entries[8]["turnId"], "turn-text");
    assert_eq!(entries[8]["status"], "completed");

    assert!(
        !session_path
            .parent()
            .unwrap()
            .join(".partial")
            .join(format!("{session_id}.json"))
            .exists(),
        "partial checkpoint is cleared after a completed turn"
    );

    let requests = transport.requests();
    assert_eq!(requests.len(), 1);
    std::fs::remove_dir_all(&root).ok();
}

// ---------------------------------------------------------------------------
// read-tool 回合
// ---------------------------------------------------------------------------

fn read_file_definition() -> Vec<Value> {
    meow_tools::tool_definitions()
        .as_array()
        .expect("tool definitions are an array")
        .iter()
        .filter(|definition| definition["function"]["name"] == "read_file")
        .cloned()
        .collect()
}

#[tokio::test]
async fn read_tool_turn_executes_the_runner_and_broadcasts_the_tool_lifecycle() {
    let root = temp_dir("read-tool");
    let workspace = root.join("workspace");
    std::fs::create_dir_all(&workspace).expect("create workspace");
    std::fs::write(workspace.join("a.txt"), "hello\n").expect("write workspace file");

    let clock = ScriptedClock::new();
    let mut session = session_for(&root, &workspace, clock.clone());
    let session_id = session.id().expect("session id");
    let session_path = session.store().file_path().to_path_buf();

    let hub = Arc::new(EventHub::new());
    let transport = Arc::new(ReplayTransport::new(vec![
        vec![
            json!({"choices": [{"delta": {"role": "assistant", "content": "I will read it."}}]}),
            json!({"choices": [{"delta": {"tool_calls": [{
                "index": 0,
                "id": "call_1",
                "type": "function",
                "function": {"name": "read_file", "arguments": "{\"path\":\"a.txt\"}"}
            }]}}]}),
            json!({
                "choices": [{"delta": {}, "finish_reason": "tool_calls"}],
                "usage": {"prompt_tokens": 100, "completion_tokens": 20, "total_tokens": 120}
            }),
        ],
        vec![
            json!({"choices": [{"delta": {"role": "assistant", "content": "Done."}}]}),
            json!({
                "choices": [{"delta": {}, "finish_reason": "stop"}],
                "usage": {"prompt_tokens": 200, "completion_tokens": 5, "total_tokens": 205}
            }),
        ],
    ]));
    let client =
        Client::with_request_ids(transport.clone(), Arc::new(|| "req-host-test".to_owned()));
    let mut host = ServerTurnHost::with_client(hub.clone(), client)
        .with_clock(Box::new(clock))
        .with_ids(Box::new(CounterIds::new("round")))
        .with_trace_id("trace-host-test");

    let plan = TurnPlan {
        session_id: session_id.clone(),
        turn_id: "turn-read".to_owned(),
        queue_id: None,
        text: "read a.txt and tell me".to_owned(),
        provider: provider(),
        messages: vec![json!({"role": "system", "content": "You are a test."})],
        tools: read_file_definition(),
        approval_mode: "auto".to_owned(),
        workspace: Some(workspace.to_string_lossy().into_owned()),
        images: Vec::new(),
        documents: Vec::new(),
    };
    let runner = host.runner(&workspace, "auto");
    let outcome = session.run_turn(&mut host, &runner, &plan).await;
    assert_eq!(outcome.status, "completed");
    assert_eq!(outcome.tool_calls, 1);
    session.close().expect("close session");

    // ---- 广播帧（顺序 = 流中提前执行只读工具的 realtime 口径）----
    let events = published(&hub);
    assert_eq!(
        field_types(&events),
        [
            "message_start",
            "checkpoint_created",
            "assistant_delta",
            "tool_call_progress",
            "usage",
            "tool_started",
            "tool_output",
            "tool_finished",
            "usage",
            "assistant_delta",
            "usage",
            "usage",
            "message_complete",
            "turn_complete",
        ]
    );
    for event in &events {
        assert_eq!(event["sessionId"], session_id.as_str());
    }
    let progress = &events[3];
    assert_eq!(progress["count"], 1);
    assert_eq!(progress["tool"], "read_file");
    assert_eq!(progress["names"], json!(["read_file"]));
    assert_eq!(progress["path"], "a.txt");
    assert_eq!(progress["chars"], 16);

    assert_eq!(events[5]["callId"], "call_1");
    assert_eq!(events[5]["tool"], "read_file");
    assert_eq!(events[5]["input"], json!({"path": "a.txt"}));
    assert_eq!(events[6]["callId"], "call_1");
    assert_eq!(events[6]["output"], "1: hello\n2: ");
    assert_eq!(events[6]["truncated"], false);
    assert_eq!(events[7]["callId"], "call_1");
    assert_eq!(events[7]["ok"], true);

    // 第一轮 final usage 带 cacheReason；第二轮同一状态不重复发 reason。
    assert_eq!(events[8]["final"], true);
    assert_eq!(events[8]["inputTokens"], 100);
    assert_eq!(events[8]["cacheReason"], "not_reported");
    assert_eq!(events[10]["roundId"], "round-0002");
    assert_eq!(events[11]["final"], true);
    assert_eq!(events[11]["inputTokens"], 200);
    assert!(events[11].get("cacheReason").is_none());
    assert_eq!(events[12]["text"], "Done.");

    let complete = &events[13];
    assert_eq!(complete["status"], "completed");
    assert_eq!(complete["turnUsage"]["inputTokens"], 300);
    assert_eq!(complete["turnUsage"]["outputTokens"], 25);
    assert_eq!(complete["turnUsage"]["totalTokens"], 325);

    // ---- 会话文件 ----
    let entries = read_entries(&session_path);
    assert_eq!(
        entries
            .iter()
            .map(|entry| entry["type"].as_str().unwrap())
            .collect::<Vec<_>>(),
        [
            "session",
            "title",
            "checkpoint",
            "turn_start",
            "message",
            "tool_call_started",
            "message",
            "usage",
            "message",
            "message",
            "usage",
            "metrics",
            "turn_end",
        ]
    );
    assert_parent_chain(&entries);

    let tool_call = &entries[5];
    assert_eq!(tool_call["turnId"], "turn-read");
    assert_eq!(tool_call["callId"], "call_1");
    assert_eq!(tool_call["tool"], "read_file");
    assert_eq!(tool_call["input"], json!({"path": "a.txt"}));

    assert_eq!(
        entries[6]["message"],
        json!({
            "role": "assistant",
            "content": "I will read it.",
            "tool_calls": [{
                "id": "call_1",
                "type": "function",
                "function": {"name": "read_file", "arguments": "{\"path\":\"a.txt\"}"}
            }]
        })
    );
    assert_eq!(
        entries[8]["message"],
        json!({
            "role": "tool",
            "content": "1: hello\n2: ",
            "tool_call_id": "call_1",
            "name": "read_file"
        })
    );
    assert_eq!(
        entries[9]["message"],
        json!({"role": "assistant", "content": "Done."})
    );
    assert_eq!(entries[7]["roundId"], "round-0001");
    assert_eq!(entries[10]["roundId"], "round-0002");

    assert!(
        !session_path
            .parent()
            .unwrap()
            .join(".partial")
            .join(format!("{session_id}.json"))
            .exists(),
        "partial checkpoint is cleared after a completed turn"
    );

    // 第二轮请求体里带上了工具回执（模型靠它继续）。
    let requests = transport.requests();
    assert_eq!(requests.len(), 2);
    assert!(
        requests[1].contains("1: hello\\n2: "),
        "second request carries the tool result"
    );
    std::fs::remove_dir_all(&root).ok();
}

// ---------------------------------------------------------------------------
// ask 模式的交互审批
// ---------------------------------------------------------------------------

fn write_file_definition() -> Vec<Value> {
    meow_tools::tool_definitions()
        .as_array()
        .expect("tool definitions are an array")
        .iter()
        .filter(|definition| definition["function"]["name"] == "write_file")
        .cloned()
        .collect()
}

/// `ask` 模式下的写类工具：回合必须停在 `approval_required`，等 `/approval/response`
/// 那侧把决定投进挂起表；批准后工具才真的执行，并 emit `approval_resolved`。
///
/// 等待发生在 `TurnHost::approve`（同步阻塞），所以这里用一条普通线程当「用户」，
/// 轮询 EventHub 拿到 `callId` 再结算——和 HTTP 路由在另一条线程上做的事一样。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ask_mode_waits_for_the_approval_route_before_writing() {
    use meow_core::approval::ApprovalDecision;
    use meow_server::approvals::{ApprovalBroker, InteractiveApproval};
    use meow_server::turn_host::AbortFlag;

    let root = temp_dir("approval");
    let workspace = root.join("workspace");
    std::fs::create_dir_all(&workspace).expect("create workspace");
    let target = workspace.join("approved.txt");

    let clock = ScriptedClock::new();
    let mut session = session_for(&root, &workspace, clock.clone());
    let session_id = session.id().expect("session id");

    let hub = Arc::new(EventHub::new());
    let transport = Arc::new(ReplayTransport::new(vec![
        vec![
            json!({"choices": [{"delta": {"role": "assistant", "content": "Writing."}}]}),
            json!({"choices": [{"delta": {"tool_calls": [{
                "index": 0,
                "id": "call_w1",
                "type": "function",
                "function": {"name": "write_file", "arguments": "{\"path\":\"approved.txt\",\"content\":\"hi\"}"}
            }]}}]}),
            json!({
                "choices": [{"delta": {}, "finish_reason": "tool_calls"}],
                "usage": {"prompt_tokens": 50, "completion_tokens": 10, "total_tokens": 60}
            }),
        ],
        vec![
            json!({"choices": [{"delta": {"role": "assistant", "content": "Written."}}]}),
            json!({
                "choices": [{"delta": {}, "finish_reason": "stop"}],
                "usage": {"prompt_tokens": 80, "completion_tokens": 4, "total_tokens": 84}
            }),
        ],
    ]));
    let client = Client::with_request_ids(transport, Arc::new(|| "req-approval".to_owned()));
    let broker = ApprovalBroker::new();
    let abort = AbortFlag::new();
    let mut host = ServerTurnHost::with_client(hub.clone(), client)
        .with_clock(Box::new(clock))
        .with_ids(Box::new(CounterIds::new("round")))
        .with_abort(abort.clone())
        .with_approval(Box::new(InteractiveApproval::new(
            broker.clone(),
            abort.clone(),
        )));

    let user = {
        let hub = hub.clone();
        let broker = broker.clone();
        std::thread::spawn(move || {
            for _ in 0..400 {
                let events = published(&hub);
                if let Some(event) = events
                    .iter()
                    .find(|event| event["type"] == "approval_required")
                {
                    let call_id = event["callId"].as_str().expect("callId").to_owned();
                    assert_eq!(event["tool"], "write_file");
                    assert!(broker.resolve(&call_id, ApprovalDecision::Approved));
                    return true;
                }
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            false
        })
    };

    let plan = TurnPlan {
        session_id: session_id.clone(),
        turn_id: "turn-approval".to_owned(),
        queue_id: None,
        text: "write approved.txt".to_owned(),
        provider: provider(),
        messages: vec![json!({"role": "system", "content": "You are a test."})],
        tools: write_file_definition(),
        approval_mode: "ask".to_owned(),
        workspace: Some(workspace.to_string_lossy().into_owned()),
        images: Vec::new(),
        documents: Vec::new(),
    };
    let runner = host.runner(&workspace, "ask");
    let outcome = session.run_turn(&mut host, &runner, &plan).await;
    assert_eq!(outcome.status, "completed");
    assert!(
        user.join().expect("approval thread"),
        "approval_required never arrived"
    );
    session.close().expect("close session");

    assert_eq!(
        std::fs::read_to_string(&target).expect("approved file exists"),
        "hi"
    );
    let events = published(&hub);
    let types = field_types(&events);
    let required = types
        .iter()
        .position(|kind| *kind == "approval_required")
        .expect("approval_required frame");
    let resolved = types
        .iter()
        .position(|kind| *kind == "approval_resolved")
        .expect("approval_resolved frame");
    assert!(required < resolved, "required then resolved: {types:?}");
    assert_eq!(events[resolved]["approved"], true);
    assert_eq!(events[resolved]["by"], "user");
    assert!(
        types.contains(&"tool_finished"),
        "tool lifecycle: {types:?}"
    );
}

fn tool_round(call_id: &str, name: &str, arguments: &str) -> Vec<Value> {
    vec![
        json!({"choices": [{"delta": {"role": "assistant", "content": "Calling."}}]}),
        json!({"choices": [{"delta": {"tool_calls": [{
            "index": 0,
            "id": call_id,
            "type": "function",
            "function": {"name": name, "arguments": arguments}
        }]}}]}),
        json!({
            "choices": [{"delta": {}, "finish_reason": "tool_calls"}],
            "usage": {"prompt_tokens": 50, "completion_tokens": 10, "total_tokens": 60}
        }),
    ]
}

fn text_round() -> Vec<Value> {
    vec![
        json!({"choices": [{"delta": {"role": "assistant", "content": "Done."}}]}),
        json!({
            "choices": [{"delta": {}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 80, "completion_tokens": 4, "total_tokens": 84}
        }),
    ]
}

fn host_with_rounds(
    root: &Path,
    workspace: &Path,
    rounds: Vec<Vec<Value>>,
    approval: Box<dyn meow_server::turn_host::ApprovalPolicy>,
) -> (Arc<EventHub>, HostSession, ServerTurnHost) {
    let clock = ScriptedClock::new();
    let session = session_for(root, workspace, clock.clone());
    let hub = Arc::new(EventHub::new());
    let transport = Arc::new(ReplayTransport::new(rounds));
    let client = Client::with_request_ids(transport, Arc::new(|| "req-policy".to_owned()));
    let host = ServerTurnHost::with_client(hub.clone(), client)
        .with_clock(Box::new(clock))
        .with_ids(Box::new(CounterIds::new("round")))
        .with_approval(approval);
    (hub, session, host)
}

#[tokio::test]
async fn auto_mode_auto_approves_in_workspace_writes_and_records_reason() {
    let root = temp_dir("auto-write");
    let workspace = root.join("workspace");
    std::fs::create_dir_all(&workspace).expect("create workspace");
    let (hub, mut session, mut host) = host_with_rounds(
        &root,
        &workspace,
        vec![
            tool_round(
                "call_auto",
                "write_file",
                r#"{"path":"auto.txt","content":"hi"}"#,
            ),
            text_round(),
        ],
        Box::new(meow_server::turn_host::DenyAll),
    );
    let plan = TurnPlan {
        session_id: session.id().expect("session id"),
        turn_id: "turn-auto".to_owned(),
        queue_id: None,
        text: "write auto.txt".to_owned(),
        provider: provider(),
        messages: vec![json!({"role": "system", "content": "You are a test."})],
        tools: write_file_definition(),
        approval_mode: "auto".to_owned(),
        workspace: Some(workspace.to_string_lossy().into_owned()),
        images: Vec::new(),
        documents: Vec::new(),
    };
    let runner = host.runner(&workspace, "auto");
    let outcome = session.run_turn(&mut host, &runner, &plan).await;
    assert_eq!(outcome.status, "completed");
    let _ = session.store_mut().flush();
    let _ = session.close();

    assert_eq!(
        std::fs::read_to_string(workspace.join("auto.txt")).expect("auto file"),
        "hi"
    );
    let events = published(&hub);
    assert!(
        !field_types(&events).contains(&"approval_required"),
        "writable-root write must not prompt in auto mode"
    );
    let entries = read_entries(&root.join("sessions").join("turn.jsonl"));
    let approval = entries
        .iter()
        .find(|entry| entry["type"] == "approval")
        .expect("approval entry");
    assert_eq!(approval["approved"], true);
    assert_eq!(approval["reason"], "writable_root");
}

#[tokio::test]
async fn remembered_command_rule_skips_the_approval_prompt() {
    let root = temp_dir("remembered-rule");
    let workspace = root.join("workspace");
    std::fs::create_dir_all(workspace.join(".meowcode")).expect("workspace");
    std::fs::write(
        workspace.join(".meowcode").join("approvals.json"),
        r#"{"version":1,"rules":[{"id":"echo-rule","tool":"run_command","match":{"kind":"command-exact","value":"echo rule-ok"},"createdAt":"2026-01-01T00:00:00.000Z"}]}"#,
    )
    .expect("write rules");
    let (hub, mut session, mut host) = host_with_rounds(
        &root,
        &workspace,
        vec![
            tool_round("call_echo", "run_command", r#"{"command":"echo rule-ok"}"#),
            text_round(),
        ],
        Box::new(meow_server::turn_host::DenyAll),
    );
    let plan = TurnPlan {
        session_id: session.id().expect("session id"),
        turn_id: "turn-rule".to_owned(),
        queue_id: None,
        text: "echo".to_owned(),
        provider: provider(),
        messages: vec![json!({"role": "system", "content": "You are a test."})],
        tools: meow_tools::tool_definitions()
            .as_array()
            .map(|tools| {
                tools
                    .iter()
                    .filter(|tool| tool["function"]["name"] == "run_command")
                    .cloned()
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default(),
        approval_mode: "ask".to_owned(),
        workspace: Some(workspace.to_string_lossy().into_owned()),
        images: Vec::new(),
        documents: Vec::new(),
    };
    let runner = host.runner(&workspace, "ask");
    let outcome = session.run_turn(&mut host, &runner, &plan).await;
    assert_eq!(outcome.status, "completed");
    let _ = session.store_mut().flush();
    let _ = session.close();

    let events = published(&hub);
    assert!(
        !field_types(&events).contains(&"approval_required"),
        "remembered rule must skip the prompt: {events:?}"
    );
    let entries = read_entries(&root.join("sessions").join("turn.jsonl"));
    let approval = entries
        .iter()
        .find(|entry| entry["type"] == "approval")
        .expect("approval entry");
    assert_eq!(approval["approved"], true);
    assert_eq!(approval["reason"], "rule");
    let tool = entries
        .iter()
        .find(|entry| entry["type"] == "message" && entry["message"]["role"] == "tool")
        .expect("tool message");
    assert!(
        tool["message"]["content"]
            .as_str()
            .unwrap_or_default()
            .contains("rule-ok")
    );
}

#[tokio::test]
async fn auto_mode_still_confirms_delete_file() {
    let root = temp_dir("auto-delete");
    let workspace = root.join("workspace");
    std::fs::create_dir_all(&workspace).expect("workspace");
    let target = workspace.join("del.txt");
    std::fs::write(&target, "keep").expect("write file");
    let (hub, mut session, mut host) = host_with_rounds(
        &root,
        &workspace,
        vec![
            tool_round("call_del", "delete_file", r#"{"path":"del.txt"}"#),
            text_round(),
        ],
        Box::new(meow_server::turn_host::DenyAll),
    );
    let plan = TurnPlan {
        session_id: session.id().expect("session id"),
        turn_id: "turn-del".to_owned(),
        queue_id: None,
        text: "delete del.txt".to_owned(),
        provider: provider(),
        messages: vec![json!({"role": "system", "content": "You are a test."})],
        tools: meow_tools::tool_definitions()
            .as_array()
            .map(|tools| {
                tools
                    .iter()
                    .filter(|tool| tool["function"]["name"] == "delete_file")
                    .cloned()
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default(),
        approval_mode: "auto".to_owned(),
        workspace: Some(workspace.to_string_lossy().into_owned()),
        images: Vec::new(),
        documents: Vec::new(),
    };
    let runner = host.runner(&workspace, "auto");
    let outcome = session.run_turn(&mut host, &runner, &plan).await;
    assert_eq!(outcome.status, "completed");
    let _ = session.store_mut().flush();
    let _ = session.close();

    assert!(
        target.exists(),
        "delete must be denied while awaiting confirmation"
    );
    let events = published(&hub);
    let required = events
        .iter()
        .find(|event| event["type"] == "approval_required")
        .expect("delete_file must ask even in auto mode");
    assert_eq!(required["tool"], "delete_file");
}
