//! 回合级 partial 契约（`fixtures/partial/`）：用真实的 `run_turn` 重放 Node 录下的回合。
//!
//! 比什么（全部逐字节）：
//! - **partial 落盘序列**：每次写的目标路径、tmp 文件名里的 uuid 后缀、JSON 原文，以及删除的时机；
//! - **收尾目录树**：`.partial/` 目录留下、里面的文件被清掉；
//! - **整份会话文件**：条目 id / parentId / 时间戳 / 半截 assistant 消息（异常分支）全对上；
//! - **事件序列**：每条 `JSON.stringify(event)` 原文；
//! - **出站请求**：每轮模型调用的 URL 与请求体原文。
//!
//! 与 `meow-session/tests/partial_contract.rs` 的分工：那边只重放存储层（谁消耗了哪个 id / 时间戳），
//! 这边跑真实回合循环，钉「什么时候写、什么时候清、异常时怎么补消息」。
//!
//! 确定性：id / 时间戳按录制顺序回放（`storeIds` / `storeDates`），墙钟按「最后一个已消耗的时间戳」
//! 推算——Node 的脚本化时钟每消耗一个 `new Date()` 前进 1s，两边只差一个恒定偏移，
//! 所有用时差算出来的字段（`durationMs` / `responseMs` / `tokensPerSecond`）因此仍然逐字节相等。
//!
//! 刻意跳过：错误分支里 Node 会补发一条 `usage` 撤回事件（`retracted: true`）——那是用量记账的
//! 契约（`meow-core` 的回合循环还没接实时样本撤回），与本文件的 partial 无关。

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use meow_core::SessionLog;
use meow_core::tools::ReadOnlyRunner;
use meow_core::turn::{TurnHost, TurnPlan, run_turn};
use meow_events::MeowEvent;
use meow_providers::net::{
    ByteStream, Client, HttpRequest, HttpResponse, Transport, TransportError,
};
use meow_session::env::{Clock, IdSource};
use meow_session::{CreateOptions, PartialObserver, SessionStore, StoreEnv};
use serde_json::Value;

const BASE_MS: f64 = 1_767_225_600_000.0; // 2026-01-01T00:00:00.000Z

fn fixture_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("fixtures")
        .join("partial")
}

fn load_cases() -> Value {
    let text =
        std::fs::read_to_string(fixture_dir().join("cases.json")).expect("读不到 cases.json");
    serde_json::from_str(&text).expect("cases.json 不是合法 JSON")
}

fn load_recorded(name: &str) -> Value {
    let path = fixture_dir().join("node").join(format!("{name}.json"));
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("读不到 {}：{error}", path.display()));
    serde_json::from_str(&text).expect("partial fixture 不是合法 JSON")
}

// ---- 脚本化的 id / 时钟：partial 写与条目写共用同一串录制值 ----

struct ScriptedIds {
    queue: VecDeque<String>,
    used: usize,
}

impl IdSource for ScriptedIds {
    fn next_uuid(&mut self) -> String {
        match self.queue.pop_front() {
            Some(value) => {
                self.used += 1;
                value
            }
            None => panic!(
                "uuid 队列耗尽（已消耗 {} 个）：回合多消耗了一个 randomUUID()",
                self.used
            ),
        }
    }
}

#[derive(Default)]
struct ClockState {
    queue: VecDeque<String>,
    last: Option<String>,
}

struct SharedClock(Arc<Mutex<ClockState>>);

impl Clock for SharedClock {
    fn now_iso(&mut self) -> String {
        let mut state = self.0.lock().expect("时钟锁中毒");
        let value = state
            .queue
            .pop_front()
            .expect("时间戳队列耗尽：回合多消耗了一个 new Date()");
        state.last = Some(value.clone());
        value
    }
}

fn millis_of(timestamp: &str) -> f64 {
    // 2026-01-01T00:00:11.000Z → 11000
    let seconds: f64 = timestamp[17..19].parse().expect("时间戳格式不对");
    seconds * 1000.0
}

// ---- partial 观察者 ----

#[derive(Default)]
struct Recorder {
    ops: Mutex<Vec<(String, String, String)>>,
}

impl PartialObserver for Recorder {
    fn wrote(&self, path: &Path, bytes: &[u8]) {
        self.ops.lock().expect("recorder 锁中毒").push((
            "write".to_owned(),
            path.display().to_string(),
            String::from_utf8_lossy(bytes).into_owned(),
        ));
    }

    fn removed(&self, path: &Path) {
        self.ops.lock().expect("recorder 锁中毒").push((
            "remove".to_owned(),
            path.display().to_string(),
            String::new(),
        ));
    }
}

// ---- 模型传输桩：按用例回放每一轮的帧 ----

struct ReplayTransport {
    rounds: Vec<Vec<Value>>,
    next: AtomicUsize,
    requests: Mutex<Vec<(String, String)>>,
}

impl ReplayTransport {
    fn new(rounds: Vec<Vec<Value>>) -> Self {
        Self {
            rounds,
            next: AtomicUsize::new(0),
            requests: Mutex::new(Vec::new()),
        }
    }

    fn take_requests(&self) -> Vec<(String, String)> {
        std::mem::take(&mut self.requests.lock().expect("requests 锁中毒"))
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
        self.requests
            .lock()
            .expect("requests 锁中毒")
            .push((request.url.clone(), body));
        let frames = self
            .rounds
            .get(index)
            .cloned()
            .unwrap_or_else(|| self.rounds.last().cloned().unwrap_or_default());
        let failure = frames.iter().find_map(|frame| {
            frame
                .get("error")
                .and_then(Value::as_str)
                .map(str::to_owned)
        });
        let delivered: Vec<Value> = frames
            .into_iter()
            .filter(|frame| frame.get("error").is_none())
            .collect();
        // 断流时不能补 `[DONE]`：客户端会当成正常收尾，读不到后面的错误
        let bytes = if failure.is_some() {
            let mut text = String::new();
            for frame in &delivered {
                text.push_str("data: ");
                text.push_str(&frame.to_string());
                text.push_str("\n\n");
            }
            text.into_bytes()
        } else {
            sse_bytes(&delivered)
        };
        Box::pin(async move {
            // 断流：先吐完已录的帧，再抛传输错误（与 Node 桩里 `controller.error` 同序）
            let mut chunks: Vec<Result<Vec<u8>, TransportError>> = vec![Ok(bytes)];
            if let Some(message) = failure {
                chunks.push(Err(TransportError::Body(message)));
            }
            let stream: ByteStream = Box::pin(futures_util::stream::iter(chunks));
            Ok(HttpResponse {
                status: 200,
                headers: Vec::new(),
                body: stream,
            })
        })
    }
}

// ---- 宿主 ----

struct TestHost {
    events: Vec<String>,
    uuid_queue: VecDeque<String>,
    clock: Arc<Mutex<ClockState>>,
    client: Client,
}

impl TurnHost for TestHost {
    fn emit(&mut self, event: MeowEvent) {
        self.events.push(event.to_json_string());
    }

    fn now_ms(&self) -> f64 {
        // Node 的脚本化 `Date.now()`：最后一个已消耗时间戳（两边差一个恒定偏移，用时差算的字段不变）
        self.clock
            .lock()
            .expect("时钟锁中毒")
            .last
            .as_deref()
            .map(millis_of)
            .unwrap_or(BASE_MS)
    }

    fn now_iso(&mut self) -> String {
        let mut state = self.clock.lock().expect("时钟锁中毒");
        let value = state
            .queue
            .pop_front()
            .expect("时间戳队列耗尽：回合多消耗了一个 new Date()");
        state.last = Some(value.clone());
        value
    }

    fn next_uuid(&mut self) -> String {
        self.uuid_queue.pop_front().expect("uuid 队列耗尽")
    }

    fn client(&self) -> Client {
        self.client.clone()
    }
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("meow-core-partial-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("建临时目录失败");
    dir
}

fn normalize(root: &Path, text: &str) -> String {
    let raw = root.display().to_string();
    let escaped = raw.replace('\\', "\\\\");
    text.split(&escaped)
        .collect::<Vec<_>>()
        .join("<root>")
        .split(&raw)
        .collect::<Vec<_>>()
        .join("<root>")
        .split(&std::process::id().to_string())
        .collect::<Vec<_>>()
        .join("<pid>")
}

fn first_difference(expected: &str, actual: &str) -> usize {
    expected
        .char_indices()
        .zip(actual.char_indices())
        .find(|((_, left), (_, right))| left != right)
        .map(|((index, _), _)| index)
        .unwrap_or_else(|| expected.len().min(actual.len()))
}

fn run_case(name: &str) {
    let cases = load_cases();
    let case = cases["cases"]
        .as_array()
        .expect("cases 不是数组")
        .iter()
        .find(|case| case["name"].as_str() == Some(name))
        .unwrap_or_else(|| panic!("cases.json 里没有 {name} 用例"));
    let recorded = load_recorded(name);

    let root = temp_dir(name);
    let workspace = root.join("workspace");
    let sessions = root.join("sessions");
    std::fs::create_dir_all(&workspace).expect("建工作区失败");
    std::fs::create_dir_all(&sessions).expect("建 sessions 目录失败");
    for (file, content) in case["workspaceFiles"]
        .as_object()
        .cloned()
        .unwrap_or_default()
    {
        let path = workspace.join(&file);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("建工作区目录失败");
        }
        std::fs::write(path, content.as_str().unwrap_or_default()).expect("写工作区文件失败");
    }

    let ids: VecDeque<String> = recorded["storeIds"]
        .as_array()
        .expect("storeIds 不是数组")
        .iter()
        .map(|value| value.as_str().unwrap_or_default().to_owned())
        .collect();
    let dates: VecDeque<String> = recorded["storeDates"]
        .as_array()
        .expect("storeDates 不是数组")
        .iter()
        .map(|value| value.as_str().unwrap_or_default().to_owned())
        .collect();
    let clock = Arc::new(Mutex::new(ClockState {
        queue: dates,
        last: None,
    }));

    let session_path = sessions.join("session.jsonl");
    let mut store = SessionStore::create_with(
        &session_path,
        workspace.to_str().expect("工作区不是 UTF-8"),
        &CreateOptions::default(),
        StoreEnv::new(
            Box::new(ScriptedIds {
                queue: ids,
                used: 0,
            }),
            Box::new(SharedClock(clock.clone())),
        ),
    )
    .expect("建会话失败");
    let recorder = Arc::new(Recorder::default());
    store.set_partial_observer(recorder.clone());
    store
        .append_title(case["title"].as_str().unwrap_or_default())
        .expect("写标题失败");

    let rounds: Vec<Vec<Value>> = case["rounds"]
        .as_array()
        .expect("rounds 不是数组")
        .iter()
        .map(|round| round.as_array().cloned().unwrap_or_default())
        .collect();
    let transport = Arc::new(ReplayTransport::new(rounds));
    let client =
        Client::with_request_ids(transport.clone(), Arc::new(|| "req-contract".to_owned()));

    // 轮次 id（`randomUUID()`）从录制的事件里按出现顺序反推
    let mut round_ids: VecDeque<String> = VecDeque::new();
    {
        let recorded_events: Vec<Value> = recorded["events"]
            .as_array()
            .expect("events 不是数组")
            .iter()
            .map(|event| {
                serde_json::from_str(event.as_str().unwrap_or_default()).expect("事件不是 JSON")
            })
            .collect();
        for event in &recorded_events {
            if event["type"] == "usage" {
                if let Some(round_id) = event["roundId"].as_str() {
                    if !round_ids.iter().any(|item| item == round_id) {
                        round_ids.push_back(round_id.to_owned());
                    }
                }
            }
        }
    }

    let provider = recorded["provider"].clone();
    let plan = TurnPlan {
        session_id: recorded["sessionId"]
            .as_str()
            .expect("fixture 缺 sessionId")
            .to_owned(),
        turn_id: {
            let entries: Vec<Value> = recorded["sessionFile"]
                .as_str()
                .unwrap_or_default()
                .lines()
                .filter(|line| !line.is_empty())
                .map(|line| serde_json::from_str(line).expect("会话行不是合法 JSON"))
                .collect();
            entries
                .iter()
                .find(|entry| entry["type"] == "turn_start")
                .and_then(|entry| entry["turnId"].as_str().map(str::to_owned))
                .expect("缺 turn_start.turnId")
        },
        queue_id: None,
        text: case["prompt"].as_str().unwrap_or_default().to_owned(),
        provider,
        messages: vec![serde_json::json!({
            "role": "system",
            "content": case["systemPrompt"].as_str().unwrap_or_default(),
        })],
        tools: recorded["requests"][0]["body"]
            .as_str()
            .and_then(|body| serde_json::from_str::<Value>(body).ok())
            .and_then(|body| body.get("tools").and_then(Value::as_array).cloned())
            .unwrap_or_default(),
        approval_mode: case["approvalMode"].as_str().unwrap_or("auto").to_owned(),
        workspace: Some(workspace.to_string_lossy().into_owned()),
        images: Vec::new(),
        documents: Vec::new(),
    };

    let runner = ReadOnlyRunner::new(&workspace);
    let mut log = SessionLog::new(&mut store);
    let mut host = TestHost {
        events: Vec::new(),
        uuid_queue: round_ids,
        clock: clock.clone(),
        client,
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("建 tokio runtime 失败");
    let outcome = runtime.block_on(run_turn(&mut host, &mut log, &runner, &plan));
    let expected_status = recorded["events"]
        .as_array()
        .expect("events 不是数组")
        .iter()
        .map(|event| serde_json::from_str::<Value>(event.as_str().unwrap_or_default()))
        .filter_map(Result::ok)
        .find(|event| event["type"] == "turn_complete")
        .and_then(|event| event["status"].as_str().map(str::to_owned))
        .expect("缺 turn_complete.status");
    assert_eq!(outcome.status, expected_status, "{name} 回合状态不一致");

    // ---- partial 落盘序列 ----
    let expected_ops = recorded["partialOps"]
        .as_array()
        .expect("partialOps 不是数组");
    let captured = recorder.ops.lock().expect("recorder 锁中毒").clone();
    assert_eq!(
        captured.len(),
        expected_ops.len(),
        "{name} partial 操作条数不一致"
    );
    for (index, expected) in expected_ops.iter().enumerate() {
        let (kind, path, content) = &captured[index];
        assert_eq!(
            kind,
            expected["op"].as_str().unwrap_or_default(),
            "{name} 第 {index} 条 partial 操作类型"
        );
        assert_eq!(
            normalize(&root, path),
            expected["path"].as_str().unwrap_or_default(),
            "{name} 第 {index} 条 partial 路径"
        );
        if kind == "write" {
            assert_eq!(
                content,
                expected["content"].as_str().unwrap_or_default(),
                "{name} 第 {index} 条 partial 原文（首个差异：{}）",
                first_difference(expected["content"].as_str().unwrap_or_default(), content)
            );
        }
    }

    // ---- 收尾目录树 ----
    let mut dirs: Vec<String> = Vec::new();
    let mut files: Vec<String> = Vec::new();
    for entry in std::fs::read_dir(&sessions).expect("读 sessions 失败") {
        let entry = entry.expect("读目录项失败");
        let name = entry.file_name().to_string_lossy().into_owned();
        if entry.file_type().expect("读文件类型失败").is_dir() {
            if name == ".readstate" {
                continue;
            }
            dirs.push(name.clone());
            for nested in std::fs::read_dir(entry.path()).expect("读子目录失败") {
                let nested = nested.expect("读目录项失败");
                let nested_name = format!("{name}/{}", nested.file_name().to_string_lossy());
                if nested.file_type().expect("读文件类型失败").is_dir() {
                    dirs.push(nested_name);
                } else {
                    files.push(nested_name);
                }
            }
        } else {
            files.push(if name == "session.jsonl" {
                "<sessionFile>".to_owned()
            } else {
                name
            });
        }
    }
    dirs.sort();
    files.sort();
    assert_eq!(
        dirs,
        recorded["tree"]["dirs"]
            .as_array()
            .expect("tree.dirs 不是数组")
            .iter()
            .map(|value| value.as_str().unwrap_or_default().to_owned())
            .collect::<Vec<_>>(),
        "{name} 收尾目录树（目录）不一致"
    );
    assert_eq!(
        files,
        recorded["tree"]["files"]
            .as_array()
            .expect("tree.files 不是数组")
            .iter()
            .map(|value| value.as_str().unwrap_or_default().to_owned())
            .collect::<Vec<_>>(),
        "{name} 收尾目录树（文件）不一致"
    );

    // ---- 请求 ----
    let requests = transport.take_requests();
    let expected_requests = recorded["requests"].as_array().expect("requests 不是数组");
    assert_eq!(
        requests.len(),
        expected_requests.len(),
        "{name} 请求次数不一致"
    );
    for (index, (url, body)) in requests.iter().enumerate() {
        let expected = &expected_requests[index];
        assert_eq!(
            url,
            expected["url"].as_str().unwrap_or_default(),
            "{name} 第 {index} 条 URL"
        );
        assert_eq!(
            body,
            expected["body"].as_str().unwrap_or_default(),
            "{name} 第 {index} 条请求体"
        );
    }

    // ---- 事件序列（撤回用量事件属于用量记账，跳过）----
    let expected_events: Vec<String> = recorded["events"]
        .as_array()
        .expect("events 不是数组")
        .iter()
        .map(|event| event.as_str().unwrap_or_default().to_owned())
        .filter(|event| !event.contains("\"retracted\":true"))
        .collect();
    assert_eq!(
        host.events.len(),
        expected_events.len(),
        "{name} 事件条数不一致"
    );
    for (index, expected) in expected_events.iter().enumerate() {
        let actual = normalize(&root, &host.events[index]);
        if actual != *expected {
            panic!(
                "{name} 第 {index} 条事件不一致\n期望: {expected}\n实际: {actual}\n首个差异位置: {}",
                first_difference(expected, &actual)
            );
        }
    }

    // ---- 会话文件逐字节 ----
    let session_text = std::fs::read_to_string(&session_path).expect("读会话文件失败");
    let normalized = normalize(&root, &session_text);
    let expected_session = recorded["sessionFile"].as_str().unwrap_or_default();
    if normalized != expected_session {
        let expected_lines: Vec<&str> = expected_session.lines().collect();
        let actual_lines: Vec<&str> = normalized.lines().collect();
        for (index, line) in expected_lines.iter().enumerate() {
            let got = actual_lines.get(index).copied().unwrap_or("<缺行>");
            if got != *line {
                panic!(
                    "{name} 会话文件第 {} 行不一致\n期望: {line}\n实际: {got}\n首个差异位置: {}",
                    index + 1,
                    first_difference(line, got)
                );
            }
        }
        panic!(
            "{name} 会话文件行数不一致：期望 {}，实际 {}",
            expected_lines.len(),
            actual_lines.len()
        );
    }

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn text_turn_writes_then_clears_partial() {
    run_case("text");
}

#[test]
fn reasoning_turn_keeps_both_halves() {
    run_case("reasoning");
}

#[test]
fn error_turn_finalizes_half_text_before_turn_end() {
    run_case("error");
}
