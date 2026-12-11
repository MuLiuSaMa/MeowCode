//! 回合契约（`fixtures/turn/`）：用真实的 `run_turn` 重放 Node 录下的回合。
//!
//! 比什么：
//! - **事件序列**：每条 `JSON.stringify(event)` 原文逐字节相等（键序、数字写法、可选字段）；
//! - **出站请求**：每轮模型调用的 URL 与请求体原文逐字节相等（请求体里带工具定义与缓存断点）。
//!
//! 覆盖 `text`（无工具）与 `read-tool`（流中提前执行的只读工具）。
//!
//! 不比什么（刻意留的）：
//! - 会话文件：`session_log` 的条目形状由 `tests/session_log.rs` 单独钉；这里只验证事件顺序，
//!   而整份文件的 `tokensPerSecond` / `responseMs` 还依赖回合计时点（见 `turn.rs` 顶部范围说明）。
//! - `approval` 用例：审批出口还没接（`approval_required` / `approval_resolved`）。
//!
//! 确定性：id、时间戳、墙钟全部脚本注入，值从 fixture 里**按写入顺序反推**，不手抄。

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use meow_core::SessionLog;
use meow_core::tools::ReadOnlyRunner;
use meow_core::turn::{TurnHost, TurnPlan, run_turn};
use meow_events::MeowEvent;
use meow_providers::net::{
    ByteStream, Client, HttpRequest, HttpResponse, Transport, TransportError,
};
use meow_session::env::{Clock, IdSource};
use meow_session::{CreateOptions, SessionStore, StoreEnv};
use serde_json::Value;

fn fixture_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("fixtures")
        .join("turn")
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
    serde_json::from_str(&text).expect("回合 fixture 不是合法 JSON")
}

struct ScriptedIds {
    queue: VecDeque<String>,
}

impl IdSource for ScriptedIds {
    fn next_uuid(&mut self) -> String {
        self.queue.pop_front().expect("uuid 队列耗尽")
    }
}

struct ScriptedClock {
    dates: VecDeque<String>,
}

impl Clock for ScriptedClock {
    fn now_iso(&mut self) -> String {
        self.dates.pop_front().expect("日期队列耗尽")
    }
}

struct ReplayTransport {
    /// 一轮 = 帧数组；`{ "cut": true }` = 断流（只回一帧空增量、不给 `[DONE]`）。
    rounds: Vec<Value>,
    next: AtomicUsize,
    requests: std::sync::Mutex<Vec<(String, String)>>,
}

impl ReplayTransport {
    fn new(rounds: Vec<Value>) -> Self {
        Self {
            rounds,
            next: AtomicUsize::new(0),
            requests: std::sync::Mutex::new(Vec::new()),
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
        let round = self
            .rounds
            .get(index)
            .cloned()
            .or_else(|| self.rounds.last().cloned())
            .unwrap_or(Value::Null);
        let bytes = match &round {
            // 断流：只回一帧空增量，没有 `finish_reason` 也没有 `[DONE]`，
            // 读流收尾时抛 `Model stream ended before completion`（可从流层重连）。
            Value::Object(object) if object.get("cut").and_then(Value::as_bool) == Some(true) => {
                b"data: {\"choices\":[{\"delta\":{}}]}

"
                .to_vec()
            }
            Value::Array(frames) => sse_bytes(frames),
            _ => sse_bytes(&[]),
        };
        let stream: ByteStream = Box::pin(futures_util::stream::once(async move { Ok(bytes) }));
        Box::pin(async move {
            Ok(HttpResponse {
                status: 200,
                headers: Vec::new(),
                body: stream,
            })
        })
    }
}

struct TestHost {
    approve: bool,
    events: Vec<String>,
    uuid_queue: VecDeque<String>,
    ms_queue: std::cell::RefCell<VecDeque<f64>>,
    iso_queue: VecDeque<String>,
    client: Client,
}

impl TurnHost for TestHost {
    fn emit(&mut self, event: MeowEvent) {
        self.events.push(event.to_json_string());
    }

    fn now_ms(&self) -> f64 {
        self.ms_queue
            .borrow_mut()
            .pop_front()
            .expect("墙钟队列耗尽：回合多取了一次当前时间")
    }

    fn now_iso(&mut self) -> String {
        self.iso_queue
            .pop_front()
            .expect("iso 队列耗尽：回合多消耗了一个时间戳")
    }

    fn next_uuid(&mut self) -> String {
        self.uuid_queue.pop_front().expect("uuid 队列耗尽")
    }

    fn client(&self) -> Client {
        self.client.clone()
    }

    fn approve(
        &mut self,
        _request: &meow_core::approval::ApprovalRequest,
    ) -> meow_core::approval::ApprovalDecision {
        if self.approve {
            meow_core::approval::ApprovalDecision::Approved
        } else {
            meow_core::approval::ApprovalDecision::Denied { feedback: None }
        }
    }
}

fn write_workspace(root: &Path, files: &[(String, String)]) {
    for (name, content) in files {
        let path = root.join(name);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("建工作区目录失败");
        }
        std::fs::write(path, content).expect("写工作区文件失败");
    }
}

fn seconds_of(timestamp: &str) -> f64 {
    // 2026-01-01T00:00:11.000Z → 11000
    let seconds: f64 = timestamp[17..19].parse().expect("时间戳格式不对");
    seconds * 1000.0
}

/// 从录制里反推脚本序列：条目 id / 时间戳按写入顺序，roundId 按 usage 事件出现顺序。
fn script_from_recorded(
    recorded: &Value,
) -> (
    VecDeque<String>,
    VecDeque<String>,
    VecDeque<String>,
    VecDeque<f64>,
) {
    let entries: Vec<Value> = recorded["sessionFile"]
        .as_str()
        .expect("sessionFile 不是字符串")
        .lines()
        .map(|line| serde_json::from_str(line).expect("会话行不是合法 JSON"))
        .collect();
    let ids: VecDeque<String>;
    let dates: VecDeque<String>;
    {
        // 存储层的脚本队列 = 条目 id / 时间戳，外加**旁路写**（partial 检查点）消耗的那份。
        //
        // Node 录下的 `dates` 是全进程 `new Date()` 的流水：条目时间戳、partial 的
        // `updatedAt`、`endedAt`、以及回合循环自己取的时刻。条目之间的那些值就是 partial
        // 写留下的（每次写消耗 `new Date()` + `randomUUID()`）；`randomUUID()` 只进 tmp
        // 文件名、随 rename 消失，所以用占位值即可——要钉的是**次数**，不是值。
        let ended_at = recorded["events"]
            .as_array()
            .expect("events 不是数组")
            .iter()
            .map(|event| serde_json::from_str::<Value>(event.as_str().unwrap_or_default()))
            .filter_map(Result::ok)
            .find(|event| event["type"] == "turn_complete")
            .and_then(|event| event["endedAt"].as_str().map(str::to_owned))
            .expect("缺 turn_complete.endedAt");
        let all_dates: Vec<String> = recorded["dates"]
            .as_array()
            .expect("dates 不是数组")
            .iter()
            .map(|value| value.as_str().unwrap_or_default().to_owned())
            .collect();
        let timestamps: Vec<String> = entries
            .iter()
            .map(|entry| {
                entry["timestamp"]
                    .as_str()
                    .or_else(|| entry["createdAt"].as_str())
                    .expect("条目缺 timestamp")
                    .to_owned()
            })
            .collect();

        let mut gaps: Vec<Vec<String>> = vec![Vec::new(); entries.len()];
        for value in &all_dates {
            if timestamps.contains(value) || *value == ended_at || *value < timestamps[0] {
                continue;
            }
            let index = timestamps
                .iter()
                .rposition(|timestamp| *timestamp < *value)
                .unwrap_or(0);
            gaps[index].push(value.clone());
        }

        let mut id_queue = VecDeque::new();
        let mut date_queue = VecDeque::new();
        for (index, entry) in entries.iter().enumerate() {
            let id = entry["id"].as_str().expect("条目缺 id");
            // 头部行的 id 就是会话 uuid；其余是 `newEntryId()` 的 16 码元产物
            id_queue.push_back(if entry["type"] == "session" {
                id.to_owned()
            } else {
                format!(
                    "{}-{}-{}-8000-000000000000",
                    &id[0..8],
                    &id[8..12],
                    &id[12..16]
                )
            });
            date_queue.push_back(timestamps[index].clone());
            for (slot, value) in gaps[index].iter().enumerate() {
                // 每次旁路写消耗一个 uuid（tmp 后缀）与一个时间戳（updatedAt）
                id_queue.push_back(format!(
                    "ffffffff{index:04x}{slot:04x}-0000-4000-8000-000000000000"
                ));
                date_queue.push_back(value.clone());
            }
        }
        ids = id_queue;
        dates = date_queue;
    }

    let events: Vec<Value> = recorded["events"]
        .as_array()
        .expect("events 不是数组")
        .iter()
        .map(|event| {
            serde_json::from_str(event.as_str().expect("事件不是字符串")).expect("事件不是 JSON")
        })
        .collect();
    let mut round_ids: VecDeque<String> = VecDeque::new();
    for event in &events {
        if event["type"] == "usage" {
            let round_id = event["roundId"]
                .as_str()
                .expect("usage 缺 roundId")
                .to_owned();
            if !round_ids.contains(&round_id) {
                round_ids.push_back(round_id);
            }
        }
    }
    let user_seconds = timestamp_of(
        entries
            .iter()
            .find(|entry| entry["type"] == "message" && entry["message"]["role"] == "user")
            .expect("缺用户消息"),
    );
    let turn_complete = events
        .iter()
        .find(|event| event["type"] == "turn_complete")
        .expect("缺 turn_complete");
    let duration_ms = turn_complete["durationMs"]
        .as_f64()
        .expect("turn_complete 缺 durationMs");
    let ended_at = turn_complete["endedAt"]
        .as_str()
        .expect("turn_complete 缺 endedAt");
    let ended_ms = seconds_of(ended_at);
    let start_ms = ended_ms - duration_ms;

    // 墙钟调用序列：回合起点 → 循环起点 → 每轮（轮首 → 每个流式增量 → 算出速度时）
    //                 → metrics → turn_complete
    //
    // 每个正文 / 思考增量都会取一次 `Date.now()`（partial 检查点的 1s 闸门），所以轮首之后
    // 要按该轮的增量条数补上同样的次数；这些取值不影响任何字节（只参与闸门比较），
    // 用轮首时刻填即可。
    let mut deltas_per_round: Vec<usize> = vec![0];
    for event in &events {
        match event["type"].as_str() {
            Some("assistant_delta") | Some("thinking_delta") => {
                *deltas_per_round.last_mut().expect("至少一轮") += 1;
            }
            Some("usage") if event["final"] == true => deltas_per_round.push(0),
            _ => {}
        }
    }
    let mut ms: Vec<f64> = vec![start_ms, user_seconds];
    let mut round = 0;
    for (index, entry) in entries.iter().enumerate() {
        if entry["type"] != "message" || entry["message"]["role"] != "assistant" {
            continue;
        }
        // 轮首时刻 = 这条 assistant 之前最后一条「喂给模型」的会话条目：正常轮次是 user/tool
        // 消息，续写轮次则隔着一条 `context_note`（输出上限衔接提示）。`tool_call_started`
        // 这类流中条目不算轮界（它在 assistant 落盘之前就写了）。
        let round_start = entries[..index]
            .iter()
            .rev()
            .find(|previous| {
                previous["type"] == "context_note"
                    || (previous["type"] == "message"
                        && matches!(
                            previous["message"]["role"].as_str(),
                            Some("user") | Some("tool")
                        ))
            })
            .map(timestamp_of)
            .expect("assistant 之前没有 user/tool/context_note 条目");
        ms.push(round_start);
        for _ in 0..deltas_per_round.get(round).copied().unwrap_or(0) {
            ms.push(round_start);
        }
        round += 1;
        // 只有出过字的轮次才会算速度（纯工具调用轮没有 roundStartedAt）
        let has_text = entry["message"]["content"]
            .as_str()
            .is_some_and(|text| !text.is_empty());
        if has_text {
            ms.push(timestamp_of(entry));
        }
    }
    let last_usage = entries
        .iter()
        .rfind(|entry| entry["type"] == "usage")
        .map(timestamp_of)
        .expect("缺 usage 条目");
    ms.push(last_usage);
    ms.push(ended_ms);
    (ids, dates, round_ids, VecDeque::from(ms))
}

fn timestamp_of(entry: &Value) -> f64 {
    seconds_of(entry["timestamp"].as_str().expect("条目缺 timestamp"))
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
    let (ids, dates, round_ids, ms) = script_from_recorded(&recorded);
    let ended_at = recorded["events"]
        .as_array()
        .expect("events 不是数组")
        .iter()
        .map(|event| serde_json::from_str::<Value>(event.as_str().unwrap_or_default()))
        .filter_map(Result::ok)
        .find(|event| event["type"] == "turn_complete")
        .and_then(|event| event["endedAt"].as_str().map(str::to_owned))
        .expect("缺 turn_complete.endedAt");

    let provider = cases["provider"].clone();
    let session_id = "00000000-0000-4000-8000-000000000000";
    let turn_id = recorded["sessionFile"]
        .as_str()
        .expect("sessionFile 不是字符串")
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).expect("会话行不是合法 JSON"))
        .find(|entry| entry["type"] == "turn_start")
        .and_then(|entry| entry["turnId"].as_str().map(str::to_owned))
        .expect("缺 turn_start.turnId");

    let root = std::env::temp_dir().join(format!("meow-core-turn-{name}-{}", std::process::id()));
    let workspace = root.join("workspace");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&workspace).expect("建临时目录失败");
    let files: Vec<(String, String)> = case["workspaceFiles"]
        .as_object()
        .map(|files| {
            files
                .iter()
                .map(|(name, content)| {
                    (
                        name.clone(),
                        content.as_str().unwrap_or_default().to_owned(),
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    write_workspace(&workspace, &files);

    let session_path = root.join("sessions").join("turn.jsonl");
    std::fs::create_dir_all(session_path.parent().unwrap()).expect("建 sessions 目录失败");
    // 会话 id 与标题条目先消耗掉前两个 id/时间戳（与 Node 的 create + appendTitle 一致）
    let mut store = SessionStore::create_with(
        &session_path,
        workspace.to_str().unwrap(),
        &CreateOptions::default(),
        StoreEnv::new(
            Box::new(ScriptedIds { queue: ids }),
            Box::new(ScriptedClock { dates }),
        ),
    )
    .expect("建会话失败");
    let settings = recorded["sessionFile"]
        .as_str()
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).expect("会话行不是合法 JSON"))
        .find(|entry| entry["type"] == "session_settings");
    if let Some(settings) = settings {
        let mut payload = serde_json::Map::new();
        for (key, value) in settings.as_object().expect("session_settings 不是对象") {
            if matches!(key.as_str(), "type" | "id" | "parentId" | "timestamp") {
                continue;
            }
            payload.insert(key.clone(), value.clone());
        }
        store
            .append_session_settings(
                &meow_session::json::JsValue::parse(&Value::Object(payload).to_string())
                    .expect("settings 解析失败"),
            )
            .expect("写 session_settings 失败");
    }
    store
        .append_title(case["title"].as_str().unwrap_or_default())
        .expect("写标题失败");

    let transport = Arc::new(ReplayTransport::new(
        case["rounds"].as_array().cloned().unwrap_or_default(),
    ));
    let client =
        Client::with_request_ids(transport.clone(), Arc::new(|| "req-contract".to_owned()));

    let mut host = TestHost {
        approve: case["approval"]["approved"].as_bool().unwrap_or(true),
        events: Vec::new(),
        uuid_queue: round_ids,
        ms_queue: std::cell::RefCell::new(ms),
        iso_queue: VecDeque::from(vec![ended_at]),
        client,
    };

    let plan = TurnPlan {
        session_id: session_id.to_owned(),
        turn_id,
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

    // 读 + 写：审批用例要真落盘（WriteRunner 由 tools_write 提供）
    let read = ReadOnlyRunner::new(&workspace);
    let write = meow_core::tools_write::WriteRunner::new(&workspace);
    struct Both<'a> {
        read: &'a ReadOnlyRunner,
        write: &'a meow_core::tools_write::WriteRunner,
    }
    impl meow_core::tools::ToolRunner for Both<'_> {
        fn is_parallel_safe(&self, name: &str) -> bool {
            self.read.is_parallel_safe(name)
        }

        fn execute(&self, call: &meow_core::tools::ToolCallInput) -> meow_core::tools::ToolOutcome {
            if meow_core::approval::requires_approval(&call.name) {
                self.write.execute(call)
            } else {
                self.read.execute(call)
            }
        }
    }
    let runner = Both {
        read: &read,
        write: &write,
    };
    let mut log = SessionLog::new(&mut store);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("建 tokio runtime 失败");
    let outcome = runtime.block_on(run_turn(&mut host, &mut log, &runner, &plan));
    assert_eq!(
        outcome.status, "completed",
        "{name} 回合失败：{:?}",
        outcome.error
    );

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

    let raw_root = root.display().to_string();
    let escaped_root = raw_root.replace('\\', "\\\\");
    let normalize = |text: &str| -> String {
        text.split(&escaped_root)
            .collect::<Vec<_>>()
            .join("<root>")
            .split(&raw_root)
            .collect::<Vec<_>>()
            .join("<root>")
    };
    let expected_events: Vec<String> = recorded["events"]
        .as_array()
        .expect("events 不是数组")
        .iter()
        .filter_map(|event| event.as_str().map(str::to_owned))
        .collect();
    assert_eq!(
        host.events.len(),
        expected_events.len(),
        "{name} 事件条数不一致"
    );
    for (index, expected) in expected_events.iter().enumerate() {
        let actual = &normalize(&host.events[index]);
        if actual != expected {
            panic!(
                "{name} 第 {index} 条事件不一致\n期望: {expected}\n实际: {actual}\n首个差异位置: {}",
                first_difference(expected, actual)
            );
        }
    }

    // ---- 会话文件逐字节 ----
    let session_text = std::fs::read_to_string(&session_path).expect("读会话文件失败");
    let raw_root = root.display().to_string();
    let escaped_root = raw_root.replace('\\', "\\\\");
    let normalized = session_text
        .split(&escaped_root)
        .collect::<Vec<_>>()
        .join("<root>")
        .split(&raw_root)
        .collect::<Vec<_>>()
        .join("<root>");
    let expected_session = recorded["sessionFile"].as_str().unwrap_or_default();
    if normalized != expected_session {
        let expected_lines: Vec<&str> = expected_session.lines().collect();
        let actual_lines: Vec<&str> = normalized.lines().collect();
        for (index, line) in expected_lines.iter().enumerate() {
            let got = actual_lines.get(index).copied().unwrap_or("<缺行>");
            if got != *line {
                panic!(
                    "{name} 会话文件第 {} 行不一致\n期望: {line}\n实际: {got}",
                    index + 1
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

fn first_difference(expected: &str, actual: &str) -> usize {
    expected
        .char_indices()
        .zip(actual.char_indices())
        .find(|((_, left), (_, right))| left != right)
        .map(|((index, _), _)| index)
        .unwrap_or_else(|| expected.len().min(actual.len()))
}

#[test]
fn text_turn_matches_recorded_events_and_requests() {
    run_case("text");
}

#[test]
fn tool_turn_matches_recorded_events_and_requests() {
    run_case("read-tool");
}

#[test]
fn approval_turn_matches_recorded_events_and_requests() {
    run_case("approval");
}

#[test]
fn truncated_turn_resumes_and_concatenates_segments() {
    run_case("truncated");
}

#[test]
fn truncated_tool_turn_skips_execution_and_resumes() {
    run_case("truncated-tool");
}

#[test]
fn reconnect_turn_resumes_after_a_cut_stream() {
    run_case("reconnect");
}

#[test]
fn empty_reply_ends_the_turn_with_empty_text() {
    run_case("empty");
}
