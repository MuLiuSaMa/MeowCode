//! 宿主工具覆盖：`run_command` 的回合契约 + `task` 的子 Agent 派发。
//!
//! 比的不是 `executeTool` 本身（那是 `fixtures/tool-exec/` 的活），而是宿主装配之后
//! **模型看到的整条回合**：
//!
//! - `run_command`（`fixtures/turn-tools/`）：真实 runtime 录制的广播帧逐字节比对，
//!   外加第二次模型请求的请求体（里面就是命令的 stdout / 退出码）；
//! - `task`（`fixtures/task/turn/`）：事件类型序列、`subagent_started` / `subagent_completed`
//!   与最终 `tool_output` 与录制一致，且不再落 `Unknown tool: task`；
//! - 只读模式：`run_command` 在 runner 边界被拦，命令根本没启动。

use std::cell::RefCell;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use futures_util::stream;
use meow_core::tools::{ToolCallInput, ToolRunner};
use meow_core::turn::{SubagentRoleConfig, TaskConfig, TurnPlan};
use meow_providers::net::{
    ByteStream, Client, HttpRequest, HttpResponse, Transport, TransportError,
};
use meow_server::events::EventHub;
use meow_server::turn_host::{
    AbortFlag, HostSession, HostToolRunner, ServerTurnHost, TaskRuntime, TurnClock,
};
use meow_session::env::format_iso_millis;
use meow_session::{Clock, CreateOptions, IdSource, StoreEnv};
use serde_json::{Value, json};

// ---------------------------------------------------------------------------
// fixture 读取
// ---------------------------------------------------------------------------

fn fixtures_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../fixtures")
}

fn load_json(path: &Path) -> Value {
    let text = std::fs::read_to_string(path)
        .unwrap_or_else(|error| panic!("读 {} 失败：{error}", path.display()));
    serde_json::from_str(&text)
        .unwrap_or_else(|error| panic!("{} 不是 JSON：{error}", path.display()))
}

fn case_of(cases: &Value, name: &str) -> Value {
    cases["cases"]
        .as_array()
        .expect("cases 不是数组")
        .iter()
        .find(|case| case["name"].as_str() == Some(name))
        .unwrap_or_else(|| panic!("cases.json 里没有 {name} 用例"))
        .clone()
}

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

/// 存储层的脚本化 id（`randomUUID()` 的序列）。
struct ScriptedIds {
    queue: VecDeque<String>,
}

impl IdSource for ScriptedIds {
    fn next_uuid(&mut self) -> String {
        self.queue.pop_front().expect("存储层 uuid 队列耗尽")
    }
}

/// 存储层的脚本化时钟：条目时间戳按录制顺序。
struct StoreClock {
    dates: VecDeque<String>,
}

impl Clock for StoreClock {
    fn now_iso(&mut self) -> String {
        self.dates.pop_front().expect("存储层时间戳队列耗尽")
    }
}

/// 回合宿主的时钟：`now_ms` 是 `Date.now()` 的流水，`now_iso` 只有收尾的 `endedAt`。
struct HostClock {
    ms: RefCell<VecDeque<f64>>,
    iso: VecDeque<String>,
}

impl TurnClock for HostClock {
    fn now_ms(&self) -> f64 {
        self.ms.borrow_mut().pop_front().expect("nowMs 队列耗尽")
    }

    fn now_iso(&mut self) -> String {
        self.iso.pop_front().expect("ISO 时间戳队列耗尽")
    }
}

// ---------------------------------------------------------------------------
// 录制 → 脚本序列
// ---------------------------------------------------------------------------

fn write_workspace(root: &Path, files: &Value) {
    for (name, content) in files.as_object().cloned().unwrap_or_default() {
        let path = root.join(&name);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("建工作区目录失败");
        }
        std::fs::write(&path, content.as_str().unwrap_or_default()).expect("写工作区文件失败");
    }
}

fn seconds_of(timestamp: &str) -> f64 {
    let seconds: f64 = timestamp[17..19].parse().expect("时间戳格式不对");
    seconds * 1000.0
}

fn timestamp_of(entry: &Value) -> f64 {
    seconds_of(entry["timestamp"].as_str().expect("条目缺 timestamp"))
}

fn session_lines(text: &str) -> Vec<Value> {
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).expect("会话行不是合法 JSON"))
        .collect()
}

/// 从录制里反推存储层的 id / 时间戳序列、宿主的 roundId 序列与 `Date.now()` 序列。
///
/// 与 `meow-core/tests/turn_contract.rs` 同一套推导：条目之间多出来的 `new Date()` 是
/// partial 检查点写的（每次消耗一个 uuid 与一个时间戳），要用占位值补回去，次数才能对上。
fn script_from_recorded(
    recorded: &Value,
) -> (
    VecDeque<String>,
    VecDeque<String>,
    VecDeque<String>,
    VecDeque<f64>,
) {
    let entries = session_lines(
        recorded["sessionFile"]
            .as_str()
            .expect("sessionFile 不是字符串"),
    );
    let events: Vec<Value> = recorded["events"]
        .as_array()
        .expect("events 不是数组")
        .iter()
        .map(|event| {
            serde_json::from_str(event.as_str().expect("事件不是字符串")).expect("事件不是 JSON")
        })
        .collect();
    let ended_at = events
        .iter()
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

    let mut ids = VecDeque::new();
    let mut dates = VecDeque::new();
    for (index, entry) in entries.iter().enumerate() {
        let id = entry["id"].as_str().expect("条目缺 id");
        // 头部行的 id 就是会话 uuid；其余是 `newEntryId()` 的 16 码元产物
        ids.push_back(if entry["type"] == "session" {
            id.to_owned()
        } else {
            format!(
                "{}-{}-{}-8000-000000000000",
                &id[0..8],
                &id[8..12],
                &id[12..16]
            )
        });
        dates.push_back(timestamps[index].clone());
        for (slot, value) in gaps[index].iter().enumerate() {
            ids.push_back(format!(
                "ffffffff{index:04x}{slot:04x}-0000-4000-8000-000000000000"
            ));
            dates.push_back(value.clone());
        }
    }

    let mut round_ids = VecDeque::new();
    for event in &events {
        if event["type"] != "usage" {
            continue;
        }
        let round_id = event["roundId"]
            .as_str()
            .expect("usage 缺 roundId")
            .to_owned();
        if !round_ids.contains(&round_id) {
            round_ids.push_back(round_id);
        }
    }

    // 墙钟调用序列：回合起点 → 循环起点 → 每轮（轮首 → 每个流式增量 → 算出速度时）
    //                 → metrics → turn_complete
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
    let ended_ms = seconds_of(&ended_at);
    let start_ms = ended_ms - duration_ms;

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
        let round_start = entries[..index]
            .iter()
            .rev()
            .find(|previous| {
                previous["type"] == "message"
                    && matches!(
                        previous["message"]["role"].as_str(),
                        Some("user") | Some("tool")
                    )
            })
            .map(timestamp_of)
            .expect("assistant 之前没有 user/tool 消息");
        ms.push(round_start);
        for _ in 0..deltas_per_round.get(round).copied().unwrap_or(0) {
            ms.push(round_start);
        }
        round += 1;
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

// ---------------------------------------------------------------------------
// 广播帧
// ---------------------------------------------------------------------------

fn published_frames(hub: &EventHub) -> Vec<String> {
    hub.subscribe()
        .replay
        .iter()
        .map(|frame| frame.frame.to_string())
        .collect()
}

fn event_payloads(frames: &[String]) -> Vec<Value> {
    frames
        .iter()
        .map(|frame| {
            let data = frame
                .lines()
                .nth(1)
                .and_then(|line| line.strip_prefix("data: "))
                .expect("帧缺 data 行");
            serde_json::from_str(data).expect("帧载荷不是 JSON")
        })
        .collect()
}

fn tool_calls(entries: &[Value]) -> Vec<ToolCallInput> {
    let mut calls = Vec::new();
    for entry in entries {
        if entry["type"] != "message" || entry["message"]["role"] != "assistant" {
            continue;
        }
        for call in entry["message"]["tool_calls"]
            .as_array()
            .cloned()
            .unwrap_or_default()
        {
            calls.push(ToolCallInput {
                id: call["id"].as_str().unwrap_or_default().to_owned(),
                name: call["function"]["name"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
                arguments: call["function"]["arguments"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
            });
        }
    }
    calls
}

// ---------------------------------------------------------------------------
// run_command 回合
// ---------------------------------------------------------------------------

async fn run_command_case(name: &str) {
    let dir = fixtures_dir().join("turn-tools");
    let cases = load_json(&dir.join("cases.json"));
    let case = case_of(&cases, name);
    let recorded = load_json(&dir.join("node").join(format!("{name}.json")));
    let (store_ids, store_dates, round_ids, ms) = script_from_recorded(&recorded);
    let ended_at = expected_event(&recorded, "turn_complete")["endedAt"]
        .as_str()
        .expect("turn_complete 缺 endedAt")
        .to_owned();

    let root = std::env::temp_dir().join(format!(
        "meow-server-turn-tools-{name}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    let workspace = root.join("workspace");
    std::fs::create_dir_all(&workspace).expect("建工作区失败");
    write_workspace(&workspace, &case["workspaceFiles"]);

    let session_path = root.join("sessions").join("turn.jsonl");
    std::fs::create_dir_all(session_path.parent().expect("会话目录")).expect("建 sessions 失败");
    let mut session = HostSession::create_with(
        &session_path,
        workspace.to_str().expect("workspace 路径不是 UTF-8"),
        &CreateOptions::default(),
        StoreEnv::new(
            Box::new(ScriptedIds { queue: store_ids }),
            Box::new(StoreClock { dates: store_dates }),
        ),
    )
    .expect("建会话失败");
    session
        .store_mut()
        .append_title(case["title"].as_str().unwrap_or_default())
        .expect("写标题失败");

    let transport = Arc::new(ReplayTransport::new(
        case["rounds"]
            .as_array()
            .expect("rounds 不是数组")
            .iter()
            .map(|round| round.as_array().cloned().unwrap_or_default())
            .collect(),
    ));
    let client =
        Client::with_request_ids(transport.clone(), Arc::new(|| "req-contract".to_owned()));

    let hub = Arc::new(EventHub::new());
    let mut host = ServerTurnHost::with_client(hub.clone(), client)
        .with_clock(Box::new(HostClock {
            ms: RefCell::new(ms),
            iso: VecDeque::from(vec![ended_at]),
        }))
        .with_ids(Box::new(ScriptedIds { queue: round_ids }))
        .with_trace_id(recorded["traceId"].as_str().unwrap_or_default());

    let entries = session_lines(
        recorded["sessionFile"]
            .as_str()
            .expect("sessionFile 不是字符串"),
    );
    let calls = tool_calls(&entries);
    assert_eq!(calls.len(), 1, "录制里每轮只有一个工具调用");
    assert_eq!(calls[0].name, "run_command");
    let turn_id = entries
        .iter()
        .find(|entry| entry["type"] == "turn_start")
        .and_then(|entry| entry["turnId"].as_str())
        .expect("缺 turn_start.turnId")
        .to_owned();
    let plan = TurnPlan {
        session_id: recorded["sessionFile"]
            .as_str()
            .expect("sessionFile 不是字符串")
            .lines()
            .next()
            .and_then(|line| serde_json::from_str::<Value>(line).ok())
            .and_then(|header| header["id"].as_str().map(str::to_owned))
            .expect("会话头缺 id"),
        turn_id,
        queue_id: None,
        text: case["prompt"].as_str().unwrap_or_default().to_owned(),
        provider: cases["provider"].clone(),
        messages: vec![json!({
            "role": "system",
            "content": case["systemPrompt"].as_str().unwrap_or_default(),
        })],
        tools: recorded["requests"][0]["body"]
            .as_str()
            .and_then(|body| serde_json::from_str::<Value>(body).ok())
            .and_then(|body| body.get("tools").and_then(Value::as_array).cloned())
            .unwrap_or_default(),
        approval_mode: entries
            .iter()
            .find(|entry| entry["type"] == "turn_start")
            .and_then(|entry| entry["approvalMode"].as_str())
            .unwrap_or("auto")
            .to_owned(),
        workspace: Some(workspace.to_string_lossy().into_owned()),
        images: Vec::new(),
        documents: Vec::new(),
    };

    let runner = host.runner(&workspace, &plan.approval_mode);
    let outcome = session.run_turn(&mut host, &runner, &plan).await;
    assert_eq!(outcome.status, "completed");
    assert_eq!(outcome.tool_calls, 1);
    session.close().expect("关闭会话失败");

    let frames = published_frames(&hub);
    let expected: Vec<String> = recorded["frames"]
        .as_array()
        .expect("frames 不是数组")
        .iter()
        .enumerate()
        .map(|(index, frame)| {
            format!(
                "id: {}
data: {}

",
                index + 1,
                frame["json"].as_str().expect("帧缺 json")
            )
        })
        .collect();
    assert_eq!(frames.len(), expected.len(), "{name}：帧数不一致");
    for (index, (actual, want)) in frames.iter().zip(&expected).enumerate() {
        assert_eq!(actual, want, "{name}：第 {} 帧与录制不一致", index + 1);
    }

    let requests: Vec<String> = recorded["requests"]
        .as_array()
        .expect("requests 不是数组")
        .iter()
        .map(|request| request["body"].as_str().expect("请求缺 body").to_owned())
        .collect();
    let actual_requests = transport.requests();
    assert_eq!(
        actual_requests.len(),
        requests.len(),
        "{name}：请求数不一致"
    );
    for (index, (actual, want)) in actual_requests.iter().zip(&requests).enumerate() {
        assert_eq!(
            actual,
            want,
            "{name}：第 {} 次请求体与录制不一致",
            index + 1
        );
    }

    let workspace_after = recorded["workspace"]
        .as_object()
        .cloned()
        .unwrap_or_default();
    for (file, content) in &workspace_after {
        let text = std::fs::read_to_string(workspace.join(file)).expect("回合后文件缺失");
        assert_eq!(
            &text,
            content.as_str().unwrap_or_default(),
            "{name}：{file} 内容变了"
        );
    }
    std::fs::remove_dir_all(&root).ok();
}

fn expected_event(recorded: &Value, kind: &str) -> Value {
    recorded["events"]
        .as_array()
        .expect("events 不是数组")
        .iter()
        .map(|event| serde_json::from_str::<Value>(event.as_str().unwrap_or_default()).unwrap())
        .find(|event| event["type"] == kind)
        .unwrap_or_else(|| panic!("录制里没有 {kind} 事件"))
}

#[tokio::test]
async fn run_command_turn_matches_the_recorded_frames_and_requests() {
    for name in ["run-command", "run-command-exit"] {
        run_command_case(name).await;
    }
}

// ---------------------------------------------------------------------------
// 只读模式
// ---------------------------------------------------------------------------

#[test]
fn read_only_blocks_run_command_before_it_spawns() {
    let dir = std::env::temp_dir().join(format!(
        "meow-server-turn-tools-read-only-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("建临时目录失败");
    let runner = HostToolRunner::new(&dir, "read-only", AbortFlag::new());
    let outcome = runner.execute(&ToolCallInput {
        id: "call-1".to_owned(),
        name: "run_command".to_owned(),
        arguments: json!({
            "command": "node -e \"require('fs').writeFileSync('ran.txt','x')\""
        })
        .to_string(),
    });
    assert!(!outcome.ok);
    assert_eq!(
        outcome.output,
        "Tool run_command blocked: the session is in read-only mode."
    );
    assert!(!dir.join("ran.txt").exists(), "只读模式下命令仍被执行了");
    std::fs::remove_dir_all(&dir).ok();
}

// ---------------------------------------------------------------------------
// task 回合
// ---------------------------------------------------------------------------

/// 从录制里反推宿主的 `next_uuid()` 顺序：父回合 roundId → agentId → 子回合 turnId + roundId。
fn task_uuid_queue(recorded: &Value) -> (VecDeque<String>, String) {
    let events: Vec<Value> = recorded["events"]
        .as_array()
        .expect("events 不是数组")
        .iter()
        .map(|event| serde_json::from_str(event.as_str().unwrap_or_default()).unwrap())
        .collect();
    let round_ids = |session_id: &str| -> Vec<String> {
        let mut found: Vec<String> = Vec::new();
        for event in &events {
            if event["type"] != "usage" || event["sessionId"] != session_id {
                continue;
            }
            let round_id = event["roundId"]
                .as_str()
                .expect("usage 缺 roundId")
                .to_owned();
            if !found.contains(&round_id) {
                found.push(round_id);
            }
        }
        found
    };
    let child = &recorded["subagentSessions"][0];
    let child_id = child["id"].as_str().expect("子会话缺 id").to_owned();
    let child_lines = session_lines(child["content"].as_str().expect("子会话不是字符串"));
    let child_turn_id = child_lines
        .iter()
        .find(|entry| entry["type"] == "turn_start")
        .and_then(|entry| entry["turnId"].as_str().map(str::to_owned))
        .expect("子会话缺 turn_start.turnId");

    let parent_rounds = round_ids(events[0]["sessionId"].as_str().unwrap_or_default());
    let child_rounds = round_ids(&child_id);
    let mut queue: VecDeque<String> = VecDeque::new();
    if let Some(first) = parent_rounds.first() {
        queue.push_back(first.clone());
    }
    queue.push_back(child_id.clone());
    queue.push_back(child_turn_id.clone());
    for round in child_rounds {
        queue.push_back(round);
    }
    for round in parent_rounds.iter().skip(1) {
        queue.push_back(round.clone());
    }
    (queue, child_id)
}

#[tokio::test]
async fn task_turn_reports_through_the_subagent_instead_of_unknown_tool() {
    let dir = fixtures_dir().join("task").join("turn");
    let cases = load_json(&dir.join("cases.json"));
    let case = case_of(&cases, "task-tool");
    let recorded = load_json(&dir.join("node").join("task-tool.json"));
    let (host_ids, child_id) = task_uuid_queue(&recorded);

    let root = std::env::temp_dir().join(format!(
        "meow-server-turn-tools-task-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    let workspace = root.join("workspace");
    std::fs::create_dir_all(&workspace).expect("建工作区失败");
    write_workspace(&workspace, &case["workspaceFiles"]);

    let sessions_dir = root.join("sessions");
    std::fs::create_dir_all(&sessions_dir).expect("建 sessions 失败");
    let session_path = sessions_dir.join("turn.jsonl");
    let mut session = HostSession::create(
        &session_path,
        workspace.to_str().expect("workspace 路径不是 UTF-8"),
    )
    .expect("建会话失败");
    session
        .store_mut()
        .append_title(case["title"].as_str().unwrap_or_default())
        .expect("写标题失败");

    let transport = Arc::new(ReplayTransport::new(
        case["rounds"]
            .as_array()
            .expect("rounds 不是数组")
            .iter()
            .map(|round| round.as_array().cloned().unwrap_or_default())
            .collect(),
    ));
    let client =
        Client::with_request_ids(transport.clone(), Arc::new(|| "req-contract".to_owned()));

    // 子 Agent 的静态输入全部来自录制：provider / 系统提示词 / 工具 / 审批模式。
    let child_request: Value =
        serde_json::from_str(recorded["requests"][1]["body"].as_str().expect("子请求体"))
            .expect("子请求体不是 JSON");
    let child_lines = session_lines(
        recorded["subagentSessions"][0]["content"]
            .as_str()
            .expect("子会话不是字符串"),
    );
    let role = SubagentRoleConfig {
        provider: cases["provider"].clone(),
        system_prompt: child_request["messages"][0]["content"]
            .as_str()
            .expect("子请求缺 system")
            .to_owned(),
        tools: child_request["tools"]
            .as_array()
            .cloned()
            .expect("子请求缺 tools"),
        deny_host_writes: false,
        approval_mode: child_lines
            .iter()
            .find(|entry| entry["type"] == "session_settings")
            .and_then(|entry| entry["approvalMode"].as_str())
            .unwrap_or("auto")
            .to_owned(),
    };
    let task = TaskRuntime::new(
        TaskConfig {
            profile_name: "标准 Agent".to_owned(),
            max_foreground: 3,
            budget: 8,
            max_depth: 2,
            depth: 0,
            sessions_dir: sessions_dir.to_string_lossy().into_owned(),
            trace_id: recorded["traceId"].as_str().unwrap_or_default().to_owned(),
            allowed_roles: vec![
                "general".to_owned(),
                "explore".to_owned(),
                "planner".to_owned(),
                "implementer".to_owned(),
                "reviewer".to_owned(),
                "verifier".to_owned(),
                "custom".to_owned(),
            ],
            plan_steps: Vec::new(),
        },
        [("explore".to_owned(), role)],
    );

    let hub = Arc::new(EventHub::new());
    let mut host = ServerTurnHost::with_client(hub.clone(), client)
        .with_clock(Box::new(StepClock))
        .with_ids(Box::new(ScriptedIds { queue: host_ids }))
        .with_task_runtime(task)
        .with_trace_id(recorded["traceId"].as_str().unwrap_or_default());

    let parent_request: Value =
        serde_json::from_str(recorded["requests"][0]["body"].as_str().expect("父请求体"))
            .expect("父请求体不是 JSON");
    let parent_header = session_lines(
        recorded["sessionFile"]
            .as_str()
            .expect("sessionFile 不是字符串"),
    );
    let turn_id = parent_header
        .iter()
        .find(|entry| entry["type"] == "turn_start")
        .and_then(|entry| entry["turnId"].as_str())
        .expect("缺 turn_start.turnId")
        .to_owned();
    let plan = TurnPlan {
        session_id: session.id().expect("会话 id"),
        turn_id,
        queue_id: None,
        text: case["prompt"].as_str().unwrap_or_default().to_owned(),
        provider: cases["provider"].clone(),
        messages: vec![json!({
            "role": "system",
            "content": case["systemPrompt"].as_str().unwrap_or_default(),
        })],
        tools: parent_request["tools"]
            .as_array()
            .cloned()
            .expect("父请求缺 tools"),
        approval_mode: "auto".to_owned(),
        workspace: Some(workspace.to_string_lossy().into_owned()),
        images: Vec::new(),
        documents: Vec::new(),
    };

    let runner = host.runner(&workspace, "auto");
    let outcome = session.run_turn(&mut host, &runner, &plan).await;
    assert_eq!(outcome.status, "completed");
    session.close().expect("关闭会话失败");

    let frames = published_frames(&hub);
    for frame in &frames {
        assert!(
            !frame.contains("Unknown tool"),
            "task 仍落到 Unknown tool：{frame}"
        );
    }
    let actual = event_payloads(&frames);
    let expected: Vec<Value> = recorded["events"]
        .as_array()
        .expect("events 不是数组")
        .iter()
        .map(|event| serde_json::from_str(event.as_str().unwrap_or_default()).unwrap())
        .collect();
    let types = |events: &[Value]| -> Vec<String> {
        events
            .iter()
            .map(|event| event["type"].as_str().unwrap_or_default().to_owned())
            .collect()
    };
    assert_eq!(types(&actual), types(&expected), "事件类型序列不一致");

    let field = |events: &[Value], kind: &str, key: &str| -> Value {
        events
            .iter()
            .find(|event| event["type"] == kind)
            .map(|event| event[key].clone())
            .unwrap_or(Value::Null)
    };
    assert_eq!(
        field(&actual, "tool_output", "output"),
        field(&expected, "tool_output", "output"),
        "task 的工具回执与录制不一致"
    );
    assert_eq!(field(&actual, "tool_finished", "ok"), Value::Bool(true));
    assert_eq!(
        field(&actual, "subagent_started", "description"),
        field(&expected, "subagent_started", "description")
    );
    assert_eq!(
        field(&actual, "subagent_started", "agentType"),
        field(&expected, "subagent_started", "agentType")
    );
    assert_eq!(
        field(&actual, "subagent_started", "agentId"),
        field(&expected, "subagent_started", "agentId"),
        "宿主的 next_uuid 顺序与录制不一致"
    );
    assert_eq!(
        field(&actual, "subagent_completed", "status"),
        field(&expected, "subagent_completed", "status")
    );
    assert_eq!(
        field(&actual, "subagent_completed", "report"),
        field(&expected, "subagent_completed", "report")
    );
    assert!(actual.iter().any(|event| {
        event["type"] == "subagent_completed" && event["agentId"] == json!(child_id)
    }));
    std::fs::remove_dir_all(&root).ok();
}

/// 递增时钟：task 用例只断言文本类字段，时间戳不需要回放录制。
struct StepClock;

impl TurnClock for StepClock {
    fn now_ms(&self) -> f64 {
        1_767_225_600_000.0
    }

    fn now_iso(&mut self) -> String {
        format_iso_millis(1_767_225_600_000)
    }
}
