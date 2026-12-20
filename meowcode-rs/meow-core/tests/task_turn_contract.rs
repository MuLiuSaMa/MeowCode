//! `task` 回合契约（`fixtures/task/turn/`）：父回合调用 `task` → 子 Agent 跑一个最小回合 →
//! 结果作为工具结果回到父回合。
//!
//! 比什么（逐字节）：
//! - **事件流水**：父 runtime 的 `onEvent` 顺序，子 Agent 事件带 `agentId` / `parentSessionId` /
//!   `agentDescription` 转发（`JSON.stringify(event)` 原文）；
//! - **广播帧**：同一批事件的 `{ ...event, traceId, seq }` 原文；
//! - **出站请求**：父/子 runtime 共用的 fetch 桩抓到的 URL 与请求体原文；
//! - **父会话文件**与**子会话文件**：含子会话头（`parentSessionId` / `agentKind` /
//!   `agentType` / `parentCallId`）、`session_settings`、`subagent` 运行/完成条目。
//!
//! 确定性：id / `new Date()` / `Date.now()` 全部脚本化。会话条目的 id 与时间戳按各文件
//! 的写入顺序反推（子 Agent 与父回合共用一个全局时钟，两个文件的条目时间戳是同一串值的
//! 子序列）；`Date.now()` 的取值由可观测字段反推：回合起点 = `endedAt - durationMs`、
//! 轮次起点 = `metrics.timestamp - responseMs`、首个增量再加 `firstTokenMs`、速度结算点 =
//! assistant 条目时间戳 + 1s（脚本时钟每消费一次 `new Date()` 前进 1s）。

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use meow_core::SessionLog;
use meow_core::task::PlanStep;
use meow_core::tools::ReadOnlyRunner;
use meow_core::turn::{SubagentRoleConfig, TaskConfig, TurnHost, TurnPlan, run_turn};
use meow_events::MeowEvent;
use meow_providers::net::{
    ByteStream, Client, HttpRequest, HttpResponse, Transport, TransportError,
};
use meow_session::env::{Clock, IdSource};
use meow_session::{CreateOptions, SessionStore, StoreEnv};
use serde_json::Value;

const PARTIAL_UUID: &str = "ffffffff-0000-4000-8000-000000000000";

fn fixture_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("fixtures")
        .join("task")
        .join("turn")
}

fn load_cases() -> Value {
    let text = std::fs::read_to_string(fixture_dir().join("cases.json"))
        .expect("读不到 task turn cases.json");
    serde_json::from_str(&text).expect("cases.json 不是合法 JSON")
}

fn load_recorded(name: &str) -> Value {
    let path = fixture_dir().join("node").join(format!("{name}.json"));
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("读不到 {}：{error}", path.display()));
    serde_json::from_str(&text).expect("task turn fixture 不是合法 JSON")
}

fn session_lines(text: &str) -> Vec<Value> {
    text.lines()
        .map(|line| serde_json::from_str(line).expect("会话行不是合法 JSON"))
        .collect()
}

fn timestamp_of(entry: &Value) -> f64 {
    seconds_of(
        entry["timestamp"]
            .as_str()
            .or_else(|| entry["createdAt"].as_str())
            .expect("条目缺 timestamp"),
    )
}

fn seconds_of(timestamp: &str) -> f64 {
    // 2026-01-01T00:00:11.000Z → 11000
    let seconds: f64 = timestamp[17..19].parse().expect("时间戳格式不对");
    seconds * 1000.0
}

fn entry_uuid(id: &str) -> String {
    format!(
        "{}-{}-{}-8000-000000000000",
        &id[0..8],
        &id[8..12],
        &id[12..16]
    )
}

/// `appendPartialDelta` 的副产物：每次写半截检查点消耗一个 `new Date()` 与一个
/// `randomUUID()`，都不进会话文件。它们在条目之间的**次数**影响后续 id / 时间戳，值不影响
/// 任何被比对的字节，所以用占位值即可。
///
/// 用例里每个有正文的 assistant 回合只有一个 delta，因此每个文本 assistant 条目之前恰好
/// 有一次旁路写。
fn is_text_assistant(entry: &Value) -> bool {
    entry["type"] == "message"
        && entry["message"]["role"] == "assistant"
        && entry["message"]["content"]
            .as_str()
            .is_some_and(|content| !content.is_empty())
}

/// 从会话文件的写入顺序反推存储层脚本队列（条目 id / 时间戳 + 旁路写的占位值）。
fn store_script(lines: &[Value], header_id_from_env: bool) -> (VecDeque<String>, VecDeque<String>) {
    let mut ids = VecDeque::new();
    let mut dates = VecDeque::new();
    for entry in lines {
        if is_text_assistant(entry) {
            ids.push_back(PARTIAL_UUID.to_owned());
            dates.push_back(
                entry["timestamp"]
                    .as_str()
                    .expect("条目缺 timestamp")
                    .to_owned(),
            );
        }
        let id = entry["id"].as_str().expect("条目缺 id");
        if entry["type"] != "session" || header_id_from_env {
            ids.push_back(if entry["type"] == "session" {
                id.to_owned()
            } else {
                entry_uuid(id)
            });
        }
        dates.push_back(
            entry["timestamp"]
                .as_str()
                .or_else(|| entry["createdAt"].as_str())
                .expect("条目缺 timestamp")
                .to_owned(),
        );
    }
    (ids, dates)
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
    rounds: Vec<Vec<Value>>,
    next: AtomicUsize,
    requests: std::sync::Mutex<Vec<(String, String)>>,
}

impl ReplayTransport {
    fn new(rounds: Vec<Vec<Value>>) -> Self {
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
        let frames = self
            .rounds
            .get(index)
            .cloned()
            .unwrap_or_else(|| self.rounds.last().cloned().unwrap_or_default());
        let bytes = sse_bytes(&frames);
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
    events: Vec<String>,
    uuid_queue: VecDeque<String>,
    ms_queue: std::cell::RefCell<VecDeque<f64>>,
    iso_queue: VecDeque<String>,
    client: Client,
    task_config: Option<TaskConfig>,
    role_config: Option<SubagentRoleConfig>,
    child_ids: VecDeque<String>,
    child_dates: VecDeque<String>,
}

impl TurnHost for TestHost {
    fn emit(&mut self, event: MeowEvent) {
        self.events.push(event.to_json_string());
    }

    fn now_ms(&self) -> f64 {
        match self.ms_queue.borrow_mut().pop_front() {
            Some(value) => value,
            None => {
                let backtrace = std::backtrace::Backtrace::force_capture();
                panic!(
                    "墙钟队列耗尽：回合多取了一次当前时间
{backtrace}"
                );
            }
        }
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

    fn task_config(&self) -> Option<TaskConfig> {
        self.task_config.clone()
    }

    fn subagent_role_config(&self, agent_type: &str) -> Option<SubagentRoleConfig> {
        (agent_type == "explore")
            .then(|| self.role_config.clone())
            .flatten()
    }

    fn create_subagent_store(
        &mut self,
        path: &Path,
        cwd: &str,
        options: &CreateOptions,
    ) -> Result<SessionStore, String> {
        let ids = std::mem::take(&mut self.child_ids);
        let dates = std::mem::take(&mut self.child_dates);
        SessionStore::create_with(
            path,
            cwd,
            options,
            StoreEnv::new(
                Box::new(ScriptedIds { queue: ids }),
                Box::new(ScriptedClock { dates }),
            ),
        )
        .map_err(|error| error.to_string())
    }
}

/// 从录制里反推宿主 `next_uuid()` 的调用顺序：
/// 父回合各轮 roundId（按 usage 事件出现顺序）→ agentId → 子回合 turnId → 子回合 roundId。
fn script_uuids(recorded: &Value, parent_session_id: &str) -> (VecDeque<String>, String) {
    let events: Vec<Value> = recorded["events"]
        .as_array()
        .expect("events 不是数组")
        .iter()
        .filter_map(|event| event.as_str())
        .map(|event| serde_json::from_str(event).expect("事件不是 JSON"))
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
    let child_session = &recorded["subagentSessions"][0];
    let child_id = child_session["id"]
        .as_str()
        .expect("子会话缺 id")
        .to_owned();
    let child_turn_id = session_lines(child_session["content"].as_str().expect("子会话不是字符串"))
        .iter()
        .find(|entry| entry["type"] == "turn_start")
        .and_then(|entry| entry["turnId"].as_str().map(str::to_owned))
        .expect("子会话缺 turn_start.turnId");
    let parent_rounds = round_ids(parent_session_id);
    let child_rounds = round_ids(&child_id);
    let mut queue: VecDeque<String> = VecDeque::new();
    if let Some(first) = parent_rounds.first() {
        queue.push_back(first.clone());
    }
    queue.push_back(child_id.clone());
    queue.push_back(child_turn_id);
    queue.extend(child_rounds);
    queue.extend(parent_rounds.iter().skip(1).cloned());
    (queue, child_id)
}

fn turn_complete(events: &[Value], session_id: &str) -> Value {
    events
        .iter()
        .find(|event| event["type"] == "turn_complete" && event["sessionId"] == session_id)
        .cloned()
        .expect("缺 turn_complete")
}

fn duration_start_ms(events: &[Value], session_id: &str) -> f64 {
    let complete = turn_complete(events, session_id);
    let ended = seconds_of(
        complete["endedAt"]
            .as_str()
            .expect("turn_complete 缺 endedAt"),
    );
    let duration = complete["durationMs"]
        .as_f64()
        .expect("turn_complete 缺 durationMs");
    ended - duration
}

fn metrics_of(lines: &[Value]) -> (f64, Option<f64>) {
    let entry = lines
        .iter()
        .find(|entry| entry["type"] == "metrics")
        .expect("会话缺 metrics");
    (timestamp_of(entry), entry["firstTokenMs"].as_f64())
}

fn response_ms(lines: &[Value]) -> f64 {
    lines
        .iter()
        .find(|entry| entry["type"] == "metrics")
        .and_then(|entry| entry["responseMs"].as_f64())
        .expect("会话缺 metrics.responseMs")
}

fn assistant_timestamp(lines: &[Value]) -> f64 {
    lines
        .iter()
        .rev()
        .find(|entry| {
            entry["type"] == "message"
                && entry["message"]["role"] == "assistant"
                && entry["message"]["content"]
                    .as_str()
                    .is_some_and(|content| !content.is_empty())
        })
        .map(timestamp_of)
        .expect("会话缺文本 assistant")
}

/// `Date.now()` 的取值由可观测字段反推（见模块头注释）。
fn script_now_ms(
    parent_lines: &[Value],
    child_lines: &[Value],
    events: &[Value],
    parent_session_id: &str,
    child_id: &str,
) -> VecDeque<f64> {
    let parent_start = duration_start_ms(events, parent_session_id);
    let parent_complete = turn_complete(events, parent_session_id);
    let parent_ended = seconds_of(
        parent_complete["endedAt"]
            .as_str()
            .expect("turn_complete 缺 endedAt"),
    );
    let (parent_metrics_at, parent_first_token) = metrics_of(parent_lines);
    let parent_loop = parent_metrics_at - response_ms(parent_lines);
    let parent_round = parent_loop + parent_first_token.unwrap_or(0.0);

    let child_start = duration_start_ms(events, child_id);
    let child_complete = turn_complete(events, child_id);
    let child_ended = seconds_of(
        child_complete["endedAt"]
            .as_str()
            .expect("turn_complete 缺 endedAt"),
    );
    let (child_metrics_at, child_first_token) = metrics_of(child_lines);
    let child_loop = child_metrics_at - response_ms(child_lines);
    let child_round = child_loop + child_first_token.unwrap_or(0.0);

    let dispatch_start = child_lines.first().map(timestamp_of).expect("子会话缺头部");
    let completed_entry = parent_lines
        .iter()
        .rev()
        .find(|entry| entry["type"] == "subagent" && entry["status"] == "completed")
        .expect("父会话缺完成的 subagent 条目");

    VecDeque::from(vec![
        parent_start,
        parent_loop,
        parent_round,
        dispatch_start,
        child_start,
        child_loop,
        child_round,
        child_round,
        assistant_timestamp(child_lines) + 1000.0,
        child_metrics_at,
        child_ended,
        timestamp_of(completed_entry),
        parent_round,
        parent_round,
        assistant_timestamp(parent_lines) + 1000.0,
        parent_metrics_at,
        parent_ended,
    ])
}

fn script_iso(
    events: &[Value],
    parent_lines: &[Value],
    parent_session_id: &str,
    child_id: &str,
) -> VecDeque<String> {
    let running = parent_lines
        .iter()
        .find(|entry| entry["type"] == "subagent" && entry["status"] == "running")
        .and_then(|entry| entry["startedAt"].as_str())
        .expect("父会话缺 running subagent.startedAt");
    let child_complete = turn_complete(events, child_id);
    let child_ended = child_complete["endedAt"]
        .as_str()
        .expect("子 turn_complete 缺 endedAt");
    let completed = parent_lines
        .iter()
        .find(|entry| entry["type"] == "subagent" && entry["status"] == "completed")
        .and_then(|entry| entry["endedAt"].as_str())
        .expect("父会话缺 completed subagent.endedAt");
    let parent_ended = turn_complete(events, parent_session_id)["endedAt"]
        .as_str()
        .expect("父 turn_complete 缺 endedAt")
        .to_owned();
    VecDeque::from(vec![
        running.to_owned(),
        child_ended.to_owned(),
        completed.to_owned(),
        parent_ended,
    ])
}

fn write_workspace(root: &Path, files: &Value) {
    if let Some(files) = files.as_object() {
        for (name, content) in files {
            let path = root.join(name);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).expect("建工作区目录失败");
            }
            std::fs::write(path, content.as_str().unwrap_or_default()).expect("写工作区文件失败");
        }
    }
}

fn normalize(text: &str, root: &Path) -> String {
    let raw_root = root.display().to_string();
    let escaped_root = raw_root.replace('\\', "\\\\");
    text.split(&escaped_root)
        .collect::<Vec<_>>()
        .join("<root>")
        .split(&raw_root)
        .collect::<Vec<_>>()
        .join("<root>")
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

    let parent_text = recorded["sessionFile"]
        .as_str()
        .expect("sessionFile 不是字符串");
    let parent_lines = session_lines(parent_text);
    let parent_session_id = parent_lines[0]["id"]
        .as_str()
        .expect("父会话缺 id")
        .to_owned();
    let child_session = &recorded["subagentSessions"]
        .as_array()
        .expect("subagentSessions 不是数组")[0];
    let child_id = child_session["id"]
        .as_str()
        .expect("子会话缺 id")
        .to_owned();
    let child_lines = session_lines(
        child_session["content"]
            .as_str()
            .expect("子会话内容不是字符串"),
    );

    let events: Vec<Value> = recorded["events"]
        .as_array()
        .expect("events 不是数组")
        .iter()
        .filter_map(|event| event.as_str())
        .map(|event| serde_json::from_str(event).expect("事件不是 JSON"))
        .collect();

    let (uuid_queue, child_id_from_script) = script_uuids(&recorded, &parent_session_id);
    assert_eq!(child_id_from_script, child_id);
    let ms_queue = script_now_ms(
        &parent_lines,
        &child_lines,
        &events,
        &parent_session_id,
        &child_id,
    );
    let iso_queue = script_iso(&events, &parent_lines, &parent_session_id, &child_id);

    let root = std::env::temp_dir().join(format!("meow-task-turn-{name}-{}", std::process::id()));
    let workspace = root.join("workspace");
    let sessions = root.join("sessions");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&workspace).expect("建临时目录失败");
    std::fs::create_dir_all(&sessions).expect("建 sessions 目录失败");
    write_workspace(&workspace, &case["workspaceFiles"]);

    // ---- 父会话（标题在录制的第一条消息之前）----
    let (parent_ids, parent_dates) = store_script(&parent_lines, true);
    let session_path = sessions.join("turn.jsonl");
    let mut parent_store = SessionStore::create_with(
        &session_path,
        workspace.to_str().unwrap(),
        &CreateOptions::default(),
        StoreEnv::new(
            Box::new(ScriptedIds { queue: parent_ids }),
            Box::new(ScriptedClock {
                dates: parent_dates,
            }),
        ),
    )
    .expect("建父会话失败");
    // 录制的父会话若有 session_settings，按无头字段重放
    if let Some(settings) = parent_lines
        .iter()
        .find(|entry| entry["type"] == "session_settings")
    {
        let mut payload = serde_json::Map::new();
        for (key, value) in settings.as_object().expect("session_settings 不是对象") {
            if matches!(key.as_str(), "type" | "id" | "parentId" | "timestamp") {
                continue;
            }
            payload.insert(key.clone(), value.clone());
        }
        parent_store
            .append_session_settings(
                &meow_session::json::JsValue::parse(&Value::Object(payload).to_string())
                    .expect("settings 解析失败"),
            )
            .expect("写 session_settings 失败");
    }
    parent_store
        .append_title(case["title"].as_str().unwrap_or_default())
        .expect("写标题失败");

    // ---- 子会话的 id / 时间戳脚本（宿主建 store 时用）----
    let (child_ids, child_dates) = store_script(&child_lines, false);

    // ---- 子 Agent 的静态装配：provider / 系统提示词 / 工具 / 审批模式都来自录制 ----
    let child_request: Value = serde_json::from_str(
        recorded["requests"][1]["body"]
            .as_str()
            .expect("第二条请求体不是字符串"),
    )
    .expect("子请求体不是 JSON");
    let role_config = SubagentRoleConfig {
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
            .expect("子会话缺 approvalMode")
            .to_owned(),
    };

    let parent_request: Value = serde_json::from_str(
        recorded["requests"][0]["body"]
            .as_str()
            .expect("第一条请求体不是字符串"),
    )
    .expect("父请求体不是 JSON");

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

    let task_config = TaskConfig {
        profile_name: "标准 Agent".to_owned(),
        max_foreground: 3,
        budget: 8,
        max_depth: 2,
        depth: 0,
        sessions_dir: sessions.to_string_lossy().into_owned(),
        trace_id: parent_session_id.clone(),
        allowed_roles: vec![
            "general".to_owned(),
            "explore".to_owned(),
            "planner".to_owned(),
            "implementer".to_owned(),
            "reviewer".to_owned(),
            "verifier".to_owned(),
            "custom".to_owned(),
        ],
        plan_steps: Vec::<PlanStep>::new(),
    };

    let mut host = TestHost {
        events: Vec::new(),
        uuid_queue,
        ms_queue: std::cell::RefCell::new(ms_queue),
        iso_queue,
        client,
        task_config: Some(task_config),
        role_config: Some(role_config),
        child_ids,
        child_dates,
    };

    let turn_id = parent_lines
        .iter()
        .find(|entry| entry["type"] == "turn_start")
        .and_then(|entry| entry["turnId"].as_str())
        .expect("父会话缺 turn_start.turnId")
        .to_owned();
    let plan = TurnPlan {
        session_id: parent_session_id.clone(),
        turn_id,
        queue_id: None,
        text: case["prompt"].as_str().unwrap_or_default().to_owned(),
        provider: cases["provider"].clone(),
        messages: vec![serde_json::json!({
            "role": "system",
            "content": case["systemPrompt"].as_str().unwrap_or_default(),
        })],
        tools: parent_request["tools"]
            .as_array()
            .cloned()
            .expect("父请求缺 tools"),
        approval_mode: case["approvalMode"].as_str().unwrap_or("auto").to_owned(),
        workspace: Some(workspace.to_string_lossy().into_owned()),
        images: Vec::new(),
        documents: Vec::new(),
    };

    let runner = ReadOnlyRunner::new(&workspace);
    let mut log = SessionLog::new(&mut parent_store);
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

    // ---- 事件 ----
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
        let actual = normalize(&host.events[index], &root);
        if actual != *expected {
            panic!(
                "{name} 第 {index} 条事件不一致\n期望: {expected}\n实际: {actual}\n首个差异位置: {}",
                first_difference(expected, &actual)
            );
        }
    }

    // ---- 广播帧 ----
    let frames = recorded["frames"].as_array().expect("frames 不是数组");
    assert_eq!(host.events.len(), frames.len(), "{name} 帧条数不一致");
    for (index, frame) in frames.iter().enumerate() {
        let expected = frame["json"].as_str().expect("frame 缺 json");
        let event = MeowEvent::from_json_str(&host.events[index]).expect("事件回读失败");
        let actual = normalize(
            &event.to_json_string_with_frame(
                recorded["traceId"].as_str().unwrap_or_default(),
                index as u64 + 1,
            ),
            &root,
        );
        assert_eq!(actual, expected, "{name} 第 {index} 帧不一致");
    }

    // ---- 父 / 子会话文件 ----
    let raw_parent = std::fs::read_to_string(&session_path).expect("读父会话失败");
    assert_eq!(
        normalize(&raw_parent, &root),
        parent_text,
        "{name} 父会话文件不一致"
    );
    let child_path = root.join(
        child_session["file"]
            .as_str()
            .expect("子会话缺 file")
            .replace('/', std::path::MAIN_SEPARATOR_STR),
    );
    let raw_child = std::fs::read_to_string(&child_path).expect("读子会话失败");
    assert_eq!(
        normalize(&raw_child, &root),
        child_session["content"]
            .as_str()
            .expect("子会话内容不是字符串"),
        "{name} 子会话文件不一致"
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn task_turn_matches_recorded_events_requests_and_sessions() {
    run_case("task-tool");
}
