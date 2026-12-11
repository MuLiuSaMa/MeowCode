//! 会话 actor 契约：单会话串行、同会话并发投递排队、跨会话并行、关停回收线程。
//!
//! 和 `tests/turn_host.rs` 一样用桩 provider 流，但这里只关心 actor 的调度形状：
//! - 同一会话两次投递一次只跑一个，第二次在第一次结束后才向模型发请求；
//! - 两条会话各自的回合真并行（用 barrier 证明不是串行），事件进同一个 EventHub 且 seq 单调，
//!   会话文件互不串；
//! - `shutdown` 会 join 线程、关会话文件，之后的投递返回 `Closed`。

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::stream;
use meow_core::turn::TurnPlan;
use meow_providers::net::{
    ByteStream, Client, HttpRequest, HttpResponse, Transport, TransportError,
};
use meow_server::events::EventHub;
use meow_server::session_actor::{ActorError, SessionActor};
use meow_server::turn_host::{HostError, HostSession, ServerTurnHost, TurnClock};
use meow_session::env::format_iso_millis;
use meow_session::{Clock, CreateOptions, IdSource, SessionError, StoreEnv};
use serde_json::{Value, json};
use tokio::sync::{Barrier, Notify};

// ---------------------------------------------------------------------------
// 桩：传输 / id / 时钟
// ---------------------------------------------------------------------------

/// 每个模型请求弹一组 SSE 帧；可以在第一个请求上装闸门，用来观察同会话是否排队。
#[derive(Default)]
struct StubTransport {
    rounds: Mutex<VecDeque<Vec<Value>>>,
    bodies: Mutex<Vec<String>>,
    gate: Mutex<Option<Arc<Notify>>>,
    barrier: Mutex<Option<Arc<Barrier>>>,
    started: Notify,
}

impl StubTransport {
    fn new(rounds: Vec<Vec<Value>>) -> Self {
        Self {
            rounds: Mutex::new(rounds.into()),
            ..Self::default()
        }
    }

    fn bodies(&self) -> Vec<String> {
        self.bodies.lock().expect("bodies mutex").clone()
    }

    /// 第一次请求在 `send` 里等这个闸门；测试用它把第一个回合卡在模型请求中。
    fn block_first_request(&self) -> Arc<Notify> {
        let gate = Arc::new(Notify::new());
        *self.gate.lock().expect("gate mutex") = Some(gate.clone());
        gate
    }

    fn with_barrier(self, barrier: Arc<Barrier>) -> Self {
        *self.barrier.lock().expect("barrier mutex") = Some(barrier);
        self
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

impl Transport for StubTransport {
    fn send<'a>(
        &'a self,
        request: HttpRequest,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<HttpResponse, TransportError>> + Send + 'a>>
    {
        let body = String::from_utf8_lossy(&request.body).into_owned();
        self.bodies.lock().expect("bodies mutex").push(body);
        self.started.notify_one();
        // 锁守卫不能跨 await：if let 的作用域会把临时守卫留到整个分支结束，
        // 所以先 clone/take 出 Arc 再进 async 块。
        let barrier = self.barrier.lock().expect("barrier mutex").clone();
        let gate = self.gate.lock().expect("gate mutex").take();
        Box::pin(async move {
            if let Some(barrier) = barrier {
                barrier.wait().await;
            }
            if let Some(gate) = gate {
                gate.notified().await;
            }
            let frames = self
                .rounds
                .lock()
                .expect("rounds mutex")
                .pop_front()
                .unwrap_or_default();
            let bytes = sse_bytes(&frames);
            let body: ByteStream = Box::pin(stream::once(async move { Ok(bytes) }));
            Ok(HttpResponse {
                status: 200,
                headers: Vec::new(),
                body,
            })
        })
    }
}

/// 递增 id：`round-0001` 这种便于在事件里认出来源。
struct CounterIds {
    prefix: &'static str,
}

/// 进程级递增：Node 的 id 来自全局 randomUUID，两条会话各自的计数器会撞出重复 id，
/// 所以这里所有 CounterIds 共用一条序列。
static ID_SEQ: AtomicU64 = AtomicU64::new(0);

impl CounterIds {
    fn new(prefix: &'static str) -> Self {
        Self { prefix }
    }
}

impl IdSource for CounterIds {
    fn next_uuid(&mut self) -> String {
        let value = ID_SEQ.fetch_add(1, Ordering::SeqCst) + 1;
        format!("{}-{value:04}", self.prefix)
    }
}

/// 共享的脚本时钟：会话条目与回合计时取同一毫秒序列。`Arc<AtomicI64>` 让它能进 actor 线程。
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
        std::env::temp_dir().join(format!("meow-session-actor-{}-{name}", std::process::id()));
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

/// 一个文本回合的模型帧：一条 delta + 收尾 usage。
fn text_frames(text: &str, input_tokens: u64) -> Vec<Value> {
    vec![
        json!({"choices": [{"delta": {"role": "assistant", "content": text}}]}),
        json!({
            "choices": [{"delta": {}, "finish_reason": "stop"}],
            "usage": {
                "prompt_tokens": input_tokens,
                "completion_tokens": 2,
                "total_tokens": input_tokens + 2
            }
        }),
    ]
}

fn plan(session_id: &str, turn_id: &str, text: &str, workspace: &Path) -> TurnPlan {
    TurnPlan {
        session_id: session_id.to_owned(),
        turn_id: turn_id.to_owned(),
        queue_id: None,
        text: text.to_owned(),
        provider: provider(),
        messages: vec![json!({"role": "system", "content": "You are a test."})],
        tools: Vec::new(),
        approval_mode: "auto".to_owned(),
        workspace: Some(workspace.to_string_lossy().into_owned()),
        images: Vec::new(),
        documents: Vec::new(),
    }
}

fn open_session(
    path: PathBuf,
    workspace: PathBuf,
    clock: ScriptedClock,
) -> Box<dyn FnOnce() -> Result<HostSession, SessionError> + Send> {
    Box::new(move || {
        let session = HostSession::create_with(
            &path,
            workspace.to_str().expect("workspace path is UTF-8"),
            &CreateOptions::default(),
            StoreEnv::new(Box::new(CounterIds::new("entry")), Box::new(clock)),
        )?;
        Ok(session)
    })
}

fn host_factory(
    hub: Arc<EventHub>,
    client: Client,
    clock: ScriptedClock,
    trace_id: &'static str,
) -> Box<dyn FnOnce() -> Result<ServerTurnHost, HostError> + Send> {
    Box::new(move || {
        Ok(ServerTurnHost::with_client(hub, client)
            .with_clock(Box::new(clock))
            .with_ids(Box::new(CounterIds::new("round")))
            .with_trace_id(trace_id))
    })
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

fn entry_types(entries: &[Value]) -> Vec<&str> {
    entries
        .iter()
        .map(|entry| entry["type"].as_str().expect("entry type"))
        .collect()
}

/// EventHub 的重放缓冲 → (seq, 载荷)；顺便校验帧里的 `id:` 与载荷 `seq` 一致。
fn published(hub: &EventHub) -> Vec<(u64, Value)> {
    hub.subscribe()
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
            (frame.seq, value)
        })
        .collect()
}

fn types_for<'a>(events: &'a [(u64, Value)], session_id: &str) -> Vec<&'a str> {
    events
        .iter()
        .filter(|(_, event)| event["sessionId"] == session_id)
        .map(|(_, event)| event["type"].as_str().expect("event type"))
        .collect()
}

const TEXT_TURN_EVENTS: [&str; 7] = [
    "message_start",
    "checkpoint_created",
    "assistant_delta",
    "usage",
    "usage",
    "message_complete",
    "turn_complete",
];

// ---------------------------------------------------------------------------
// 单会话
// ---------------------------------------------------------------------------

#[test]
fn the_handle_is_send_and_sync() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<SessionActor>();
}

#[tokio::test]
async fn one_session_runs_two_turns_serially_and_logs_both() {
    let root = temp_dir("serial");
    let workspace = root.join("workspace");
    std::fs::create_dir_all(&workspace).expect("create workspace");
    let path = root.join("sessions").join("serial.jsonl");

    let clock = ScriptedClock::new();
    let transport = Arc::new(StubTransport::new(vec![
        text_frames("First answer.", 30),
        text_frames("Second answer.", 40),
    ]));
    let client =
        Client::with_request_ids(transport.clone(), Arc::new(|| "req-actor-test".to_owned()));
    let hub = Arc::new(EventHub::new());

    let actor = SessionActor::spawn_with(
        open_session(path.clone(), workspace.clone(), clock.clone()),
        host_factory(hub.clone(), client, clock, "trace-actor-test"),
    )
    .expect("spawn actor");
    let session_id = actor.session_id().to_owned();

    let first = actor
        .run_turn(plan(&session_id, "turn-1", "first prompt", &workspace))
        .await
        .expect("first turn");
    let second = actor
        .run_turn(plan(&session_id, "turn-2", "second prompt", &workspace))
        .await
        .expect("second turn");
    assert_eq!((first.status, first.tool_calls), ("completed", 0));
    assert_eq!((second.status, second.tool_calls), ("completed", 0));

    // ---- 事件：两轮都在同一个 hub 里，seq 全局递增 ----
    let events = published(&hub);
    let seqs: Vec<u64> = events.iter().map(|(seq, _)| *seq).collect();
    assert_eq!(seqs, (1..=14).collect::<Vec<u64>>());
    let expected: Vec<&str> = TEXT_TURN_EVENTS
        .iter()
        .copied()
        .chain(TEXT_TURN_EVENTS)
        .collect();
    assert_eq!(types_for(&events, &session_id), expected);
    for (_, event) in &events {
        assert_eq!(event["sessionId"], session_id.as_str());
        assert_eq!(event["traceId"], "trace-actor-test");
    }
    let completes: Vec<&Value> = events
        .iter()
        .filter(|(_, event)| event["type"] == "turn_complete")
        .map(|(_, event)| event)
        .collect();
    assert_eq!(completes[0]["turnId"], "turn-1");
    assert_eq!(completes[1]["turnId"], "turn-2");

    // ---- 会话文件：同一份文件里两轮按顺序、parentId 连续 ----
    let entries = read_entries(&path);
    assert_eq!(
        entry_types(&entries),
        [
            "session",
            "checkpoint",
            "turn_start",
            "message",
            "message",
            "usage",
            "metrics",
            "turn_end",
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
    assert_eq!(entries[2]["turnId"], "turn-1");
    assert_eq!(entries[2]["text"], "first prompt");
    assert_eq!(entries[4]["message"]["content"], "First answer.");
    assert_eq!(entries[9]["turnId"], "turn-2");
    assert_eq!(entries[9]["text"], "second prompt");
    assert_eq!(entries[11]["message"]["content"], "Second answer.");

    let bodies = transport.bodies();
    assert_eq!(bodies.len(), 2);
    assert!(bodies[0].contains("first prompt"));
    assert!(bodies[1].contains("second prompt"));

    actor.shutdown().await.expect("shutdown");
    assert!(actor.is_finished());
    assert!(matches!(
        actor
            .run_turn(plan(&session_id, "turn-3", "too late", &workspace))
            .await,
        Err(ActorError::Closed)
    ));
    // 幂等：第二次 shutdown 不报错
    actor.shutdown().await.expect("second shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

// ---------------------------------------------------------------------------
// 同会话并发投递：排队
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_request_on_the_same_session_queues_behind_the_running_turn() {
    let root = temp_dir("queue");
    let workspace = root.join("workspace");
    std::fs::create_dir_all(&workspace).expect("create workspace");
    let path = root.join("sessions").join("queue.jsonl");

    let clock = ScriptedClock::new();
    let transport = Arc::new(StubTransport::new(vec![
        text_frames("First answer.", 30),
        text_frames("Second answer.", 40),
    ]));
    let gate = transport.block_first_request();
    let client =
        Client::with_request_ids(transport.clone(), Arc::new(|| "req-actor-test".to_owned()));
    let hub = Arc::new(EventHub::new());

    let actor = Arc::new(
        SessionActor::spawn_with(
            open_session(path.clone(), workspace.clone(), clock.clone()),
            host_factory(hub.clone(), client, clock.clone(), "trace-queue"),
        )
        .expect("spawn actor"),
    );
    let session_id = actor.session_id().to_owned();

    let first = tokio::spawn({
        let actor = actor.clone();
        let session_id = session_id.clone();
        let workspace = workspace.clone();
        async move {
            actor
                .run_turn(plan(&session_id, "turn-1", "first prompt", &workspace))
                .await
        }
    });
    tokio::time::timeout(Duration::from_secs(5), transport.started.notified())
        .await
        .expect("first request reaches the transport");
    assert_eq!(transport.bodies().len(), 1);

    let second = tokio::spawn({
        let actor = actor.clone();
        let session_id = session_id.clone();
        let workspace = workspace.clone();
        async move {
            actor
                .run_turn(plan(&session_id, "turn-2", "second prompt", &workspace))
                .await
        }
    });
    // 第一个回合还卡在模型请求里：第二个回合只能排队，不能开始发请求
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        transport.bodies().len(),
        1,
        "the second turn must not reach the model while the first is running"
    );
    assert!(
        !second.is_finished(),
        "the second turn must still be queued"
    );

    gate.notify_one();
    let first = first.await.expect("join first");
    let second = second.await.expect("join second");
    assert_eq!(first.expect("first turn").status, "completed");
    assert_eq!(second.expect("second turn").status, "completed");

    // FIFO：第二次投递在第一次之后才发模型请求
    let bodies = transport.bodies();
    assert_eq!(bodies.len(), 2);
    assert!(bodies[0].contains("first prompt"));
    assert!(bodies[1].contains("second prompt"));

    let entries = read_entries(&path);
    let texts: Vec<&str> = entries
        .iter()
        .filter(|entry| entry["type"] == "turn_start")
        .map(|entry| entry["text"].as_str().expect("turn text"))
        .collect();
    assert_eq!(texts, ["first prompt", "second prompt"]);

    actor.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

// ---------------------------------------------------------------------------
// 跨会话并行
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_sessions_run_in_parallel_with_isolated_files_and_monotonic_events() {
    let root = temp_dir("parallel");
    let workspace_a = root.join("workspace-a");
    let workspace_b = root.join("workspace-b");
    std::fs::create_dir_all(&workspace_a).expect("create workspace a");
    std::fs::create_dir_all(&workspace_b).expect("create workspace b");
    let path_a = root.join("sessions").join("a.jsonl");
    let path_b = root.join("sessions").join("b.jsonl");

    // 两个 actor 都要到达 barrier 才放行：若宿主管了全局锁、会话只能串行，这里会超时。
    let barrier = Arc::new(Barrier::new(2));
    let transport_a = Arc::new(
        StubTransport::new(vec![text_frames("Alpha answer.", 10)]).with_barrier(barrier.clone()),
    );
    let transport_b =
        Arc::new(StubTransport::new(vec![text_frames("Beta answer.", 20)]).with_barrier(barrier));
    let hub = Arc::new(EventHub::new());
    let clock_a = ScriptedClock::new();
    let clock_b = ScriptedClock::new();

    let actor_a = SessionActor::spawn_with(
        open_session(path_a.clone(), workspace_a.clone(), clock_a.clone()),
        host_factory(
            hub.clone(),
            Client::with_request_ids(transport_a, Arc::new(|| "req-a".to_owned())),
            clock_a,
            "trace-a",
        ),
    )
    .expect("spawn actor a");
    let actor_b = SessionActor::spawn_with(
        open_session(path_b.clone(), workspace_b.clone(), clock_b.clone()),
        host_factory(
            hub.clone(),
            Client::with_request_ids(transport_b, Arc::new(|| "req-b".to_owned())),
            clock_b,
            "trace-b",
        ),
    )
    .expect("spawn actor b");
    let id_a = actor_a.session_id().to_owned();
    let id_b = actor_b.session_id().to_owned();
    assert_ne!(id_a, id_b);

    let (outcome_a, outcome_b) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(
            actor_a.run_turn(plan(&id_a, "turn-a", "alpha prompt", &workspace_a)),
            actor_b.run_turn(plan(&id_b, "turn-b", "beta prompt", &workspace_b)),
        )
    })
    .await
    .expect("both sessions run concurrently");
    assert_eq!(outcome_a.expect("turn a").status, "completed");
    assert_eq!(outcome_b.expect("turn b").status, "completed");

    // ---- 共享 EventHub：seq 单调，归属按 sessionId 分开 ----
    let events = published(&hub);
    let seqs: Vec<u64> = events.iter().map(|(seq, _)| *seq).collect();
    assert_eq!(seqs, (1..=14).collect::<Vec<u64>>());
    assert_eq!(types_for(&events, &id_a), TEXT_TURN_EVENTS);
    assert_eq!(types_for(&events, &id_b), TEXT_TURN_EVENTS);
    for (_, event) in &events {
        let session = event["sessionId"].as_str().expect("sessionId");
        assert!(
            session == id_a || session == id_b,
            "unexpected session {session}"
        );
        assert!(
            event["traceId"] == "trace-a" || event["traceId"] == "trace-b",
            "unexpected traceId"
        );
    }

    // ---- 两个会话文件互不串 ----
    let entries_a = read_entries(&path_a);
    let entries_b = read_entries(&path_b);
    assert_eq!(entries_a[0]["id"], id_a.as_str());
    assert_eq!(entries_b[0]["id"], id_b.as_str());
    assert_eq!(entries_a[2]["text"], "alpha prompt");
    assert_eq!(entries_b[2]["text"], "beta prompt");
    assert_eq!(entries_a[4]["message"]["content"], "Alpha answer.");
    assert_eq!(entries_b[4]["message"]["content"], "Beta answer.");
    let text_a = std::fs::read_to_string(&path_a).unwrap();
    let text_b = std::fs::read_to_string(&path_b).unwrap();
    assert!(!text_a.contains("Beta answer."));
    assert!(!text_b.contains("Alpha answer."));
    assert_parent_chain(&entries_a);
    assert_parent_chain(&entries_b);

    actor_a.shutdown().await.expect("shutdown a");
    actor_b.shutdown().await.expect("shutdown b");
    let _ = std::fs::remove_dir_all(&root);
}

// ---------------------------------------------------------------------------
// 退出 / 清理 / 错误
// ---------------------------------------------------------------------------

#[tokio::test]
async fn shutdown_joins_the_thread_and_closes_the_session() {
    let root = temp_dir("shutdown");
    let workspace = root.join("workspace");
    std::fs::create_dir_all(&workspace).expect("create workspace");
    let path = root.join("sessions").join("shutdown.jsonl");

    let clock = ScriptedClock::new();
    let transport = Arc::new(StubTransport::new(vec![text_frames("Bye.", 10)]));
    let client = Client::with_request_ids(transport, Arc::new(|| "req-actor-test".to_owned()));
    let hub = Arc::new(EventHub::new());
    let actor = SessionActor::spawn_with(
        open_session(path.clone(), workspace.clone(), clock.clone()),
        host_factory(hub, client, clock, "trace-shutdown"),
    )
    .expect("spawn actor");
    let session_id = actor.session_id().to_owned();
    actor
        .run_turn(plan(&session_id, "turn-1", "bye", &workspace))
        .await
        .expect("turn");

    actor.shutdown().await.expect("shutdown");
    assert!(actor.is_finished(), "shutdown joins the actor thread");

    let entries = read_entries(&path);
    assert_eq!(entries.last().unwrap()["type"], "turn_end");
    assert!(
        !path
            .parent()
            .unwrap()
            .join(".partial")
            .join(format!("{session_id}.json"))
            .exists(),
        "the partial checkpoint is cleared before the actor exits"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_session_that_fails_to_open_is_reported_to_the_caller() {
    fn panic_host() -> Result<ServerTurnHost, HostError> {
        panic!("the host factory must not run when the session cannot be opened")
    }
    let error = SessionActor::spawn_with(|| Err(SessionError::HeaderMissing), panic_host)
        .err()
        .expect("spawn must fail");
    assert!(matches!(
        &error,
        ActorError::Session(SessionError::HeaderMissing)
    ));
    assert_eq!(
        error.to_string(),
        "session error: Session header is missing."
    );
}

#[tokio::test]
async fn a_turn_for_another_session_is_rejected_without_touching_the_file() {
    let root = temp_dir("wrong-session");
    let workspace = root.join("workspace");
    std::fs::create_dir_all(&workspace).expect("create workspace");
    let path = root.join("sessions").join("wrong.jsonl");

    let clock = ScriptedClock::new();
    let transport = Arc::new(StubTransport::new(vec![text_frames("Nope.", 10)]));
    let client = Client::with_request_ids(transport, Arc::new(|| "req-actor-test".to_owned()));
    let actor = SessionActor::spawn_with(
        open_session(path.clone(), workspace.clone(), clock.clone()),
        host_factory(Arc::new(EventHub::new()), client, clock, "trace-wrong"),
    )
    .expect("spawn actor");
    let session_id = actor.session_id().to_owned();
    let error = actor
        .run_turn(plan("some-other-session", "turn-x", "hello", &workspace))
        .await
        .expect_err("mismatched session id must be rejected");
    assert!(matches!(
        error,
        ActorError::WrongSession { ref expected, ref got }
            if expected == &session_id && got == "some-other-session"
    ));
    let entries = read_entries(&path);
    assert_eq!(
        entry_types(&entries),
        ["session"],
        "a rejected turn writes nothing"
    );

    actor.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}
