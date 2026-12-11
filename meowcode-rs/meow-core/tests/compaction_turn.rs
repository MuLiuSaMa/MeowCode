//! 回合内压缩的契约（`fixtures/context/compaction-turn/`）：用真实的 `run_turn` 重放 Node 录的回合。
//!
//! 比什么：
//! - **出站请求体**：三条请求逐字节相等 —— 第 1 条正式请求（被 413 打回）、第 2 条摘要请求
//!   （复用前缀 / 专用降级梯的输入怎么拼、`max_tokens`、`tool_choice`）、第 3 条重发请求
//!   （摘要插在头部之后的消息链）；
//! - **事件序列**：`compaction_started` / `compaction_completed` 的位置、失败那一轮的
//!   `usage(retracted)`、以及重发轮的正常用量逐字节相等；
//! - **会话文件**：`compaction_started` / 摘要 usage / `compaction_summary`（含
//!   `keepRecentMessages` 与 `thinkingKeepFromRetained`）/ 衔接语 / `compaction_end` 的键序；
//! - **id / 时间戳消耗**：宿主 uuid 队列（roundId × 2 + compactionId）与脚本化时钟的消耗
//!   必须与录制一致。
//!
//! 两个用例：
//! - `compact-overflow`：32k 窗口，摘要走复用前缀（`tool_choice: "none"`），`<summary>` 落盘；
//! - `compact-summary-fails`：8k 窗口、摘要请求 400 → 零模型兜底（`HISTORY_DROPPED_SUMMARY`）。
//!
//! 录制：`node scripts/rust-compaction-turn-contract.mjs record`。

use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use meow_core::SessionLog;
use meow_core::context_hook::PrefixBaseline;
use meow_core::turn::{TurnHost, TurnPlan, run_turn};
use meow_events::MeowEvent;
use meow_providers::net::{
    ByteStream, Client, HttpRequest, HttpResponse, Transport, TransportError,
};
use meow_session::env::{Clock, IdSource, format_iso_millis};
use meow_session::{CreateOptions, SessionStore, StoreEnv};
use serde_json::Value;

fn fixture_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("fixtures")
        .join("context")
        .join("compaction-turn")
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
    serde_json::from_str(&text).expect("压缩 fixture 不是合法 JSON")
}

/// 录制时的基准墙钟（`2026-01-01T00:00:00.000Z`）。
fn base_ms(recorded: &Value) -> f64 {
    let first = recorded["dates"]
        .as_array()
        .and_then(|dates| dates.first())
        .and_then(Value::as_str)
        .unwrap_or("2026-01-01T00:00:00.000Z");
    let days = days_since_epoch(&first[0..10]);
    let hours: f64 = first[11..13].parse().expect("时间戳小时格式不对");
    let minutes: f64 = first[14..16].parse().expect("时间戳分钟格式不对");
    let seconds: f64 = first[17..19].parse().expect("时间戳秒格式不对");
    let millis: f64 = first[20..23].parse().expect("时间戳毫秒格式不对");
    days * 86_400_000.0 + hours * 3_600_000.0 + minutes * 60_000.0 + seconds * 1000.0 + millis
}

/// 公历日期 → 1970-01-01 起的天数（Howard Hinnant 的 days_from_civil）。
fn days_since_epoch(date: &str) -> f64 {
    let year: i64 = date[0..4].parse().expect("日期年份格式不对");
    let month: i64 = date[5..7].parse().expect("日期月份格式不对");
    let day: i64 = date[8..10].parse().expect("日期日格式不对");
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let yoe = year - era * 400;
    let month = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * month + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    (era * 146_097 + doe - 719_468) as f64
}

/// 存储层的 uuid 源：条目 id 按录制顺序回放（含 partial 检查点旁路写占用的那份）。
struct ScriptedIds {
    queue: std::collections::VecDeque<String>,
}

impl IdSource for ScriptedIds {
    fn next_uuid(&mut self) -> String {
        self.queue.pop_front().expect("存储层 uuid 队列耗尽")
    }
}

/// 契约测试的时钟：`new Date()` 每次前进一格，`Date.now()` 读当前格。
struct ScriptedClock {
    index: Rc<Cell<u64>>,
    base_ms: f64,
}

impl ScriptedClock {
    fn now_ms(&self) -> f64 {
        self.base_ms + self.index.get() as f64 * 1000.0
    }
}

impl Clock for ScriptedClock {
    fn now_iso(&mut self) -> String {
        let millis = self.now_ms();
        self.index.set(self.index.get() + 1);
        format_iso_millis(millis as i64)
    }
}

struct ReplayTransport {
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
        let step = self
            .rounds
            .get(index)
            .cloned()
            .unwrap_or_else(|| self.rounds.last().cloned().unwrap_or(Value::Null));
        // "overflow"：413（溢出）；{ status, body }：错误响应；{ frames }：SSE 分块
        if step == Value::String("overflow".to_owned()) {
            let stream: ByteStream = Box::pin(futures_util::stream::once(async move {
                Ok(b"{\"error\":{\"message\":\"prompt is too long: 41234 tokens > 32768 maximum\",\"type\":\"invalid_request_error\"}}".to_vec())
            }));
            return Box::pin(async move {
                Ok(HttpResponse {
                    status: 413,
                    headers: Vec::new(),
                    body: stream,
                })
            });
        }
        if let Some(status) = step.get("status").and_then(Value::as_u64) {
            let body = step["body"]
                .as_str()
                .unwrap_or_default()
                .as_bytes()
                .to_vec();
            let stream: ByteStream = Box::pin(futures_util::stream::once(async move { Ok(body) }));
            return Box::pin(async move {
                Ok(HttpResponse {
                    status: status as u16,
                    headers: Vec::new(),
                    body: stream,
                })
            });
        }
        let frames = step["frames"].as_array().cloned().unwrap_or_default();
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
    uuid_queue: std::collections::VecDeque<String>,
    clock: ScriptedClock,
    events: Vec<String>,
    client: Client,
    baseline: Option<PrefixBaseline>,
}

impl TurnHost for TestHost {
    fn emit(&mut self, event: MeowEvent) {
        self.events.push(event.to_json_string());
    }

    fn now_ms(&self) -> f64 {
        self.clock.now_ms()
    }

    fn now_iso(&mut self) -> String {
        self.clock.now_iso()
    }

    fn next_uuid(&mut self) -> String {
        self.uuid_queue.pop_front().expect("宿主 uuid 队列耗尽")
    }

    fn client(&self) -> Client {
        self.client.clone()
    }

    fn prefix_baseline(&self, _session_id: &str, _provider_id: &str) -> Option<PrefixBaseline> {
        self.baseline.clone()
    }

    fn store_prefix_baseline(
        &mut self,
        _session_id: &str,
        _provider_id: &str,
        baseline: PrefixBaseline,
    ) {
        self.baseline = Some(baseline);
    }

    fn prefix_clock_ms(&self) -> Option<f64> {
        Some(self.clock.now_ms())
    }
}

fn write_workspace(root: &Path, files: &Value) {
    for (name, content) in files.as_object().cloned().unwrap_or_default() {
        let path = root.join(&name);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("建工作区目录失败");
        }
        std::fs::write(path, content.as_str().unwrap_or_default()).expect("写工作区文件失败");
    }
}

/// 从录制里反推两串 id：存储层的条目 id（按文件顺序 + 旁路写占位）与回合循环的 uuid。
fn script_from_recorded(
    recorded: &Value,
) -> (
    std::collections::VecDeque<String>,
    std::collections::VecDeque<String>,
) {
    let entries: Vec<Value> = recorded["sessionFile"]
        .as_str()
        .expect("sessionFile 不是字符串")
        .lines()
        .filter(|line| !line.is_empty())
        .map(|line| serde_json::from_str(line).expect("会话行不是合法 JSON"))
        .collect();
    let dates: Vec<String> = recorded["dates"]
        .as_array()
        .expect("dates 不是数组")
        .iter()
        .map(|value| value.as_str().unwrap_or_default().to_owned())
        .collect();
    let ended_at = recorded["events"]
        .as_array()
        .expect("events 不是数组")
        .iter()
        .map(|event| serde_json::from_str::<Value>(event.as_str().unwrap_or_default()))
        .filter_map(Result::ok)
        .find(|event| event["type"] == "turn_complete")
        .and_then(|event| event["endedAt"].as_str().map(str::to_owned))
        .expect("缺 turn_complete.endedAt");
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
    // 条目之间的 `new Date()` 只可能是 partial 检查点：每次旁路写消耗一个时间戳与一个 uuid
    let mut gaps: Vec<Vec<String>> = vec![Vec::new(); entries.len()];
    for value in &dates {
        if timestamps.contains(value) || *value == ended_at || *value < timestamps[0] {
            continue;
        }
        let index = timestamps
            .iter()
            .rposition(|timestamp| *timestamp < *value)
            .unwrap_or(0);
        gaps[index].push(value.clone());
    }
    let mut ids = std::collections::VecDeque::new();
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
        for slot in 0..gaps[index].len() {
            ids.push_back(format!(
                "ffffffff{index:04x}{slot:04x}-0000-4000-8000-000000000000"
            ));
        }
    }
    let host_ids = recorded["hostUuids"]
        .as_array()
        .expect("hostUuids 不是数组")
        .iter()
        .map(|value| value.as_str().expect("hostUuids 不是字符串").to_owned())
        .collect();
    (ids, host_ids)
}

fn normalize(root: &Path, text: &str) -> String {
    let raw_root = root.display().to_string();
    let escaped_root = raw_root.replace('\\', "\\\\");
    text.split(&escaped_root)
        .collect::<Vec<_>>()
        .join("<root>")
        .split(&raw_root)
        .collect::<Vec<_>>()
        .join("<root>")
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
    let base = base_ms(&recorded);

    let root = std::env::temp_dir().join(format!(
        "meow-compaction-turn-{name}-{}",
        std::process::id()
    ));
    let workspace = root.join("workspace");
    let sessions = root.join("sessions");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&workspace).expect("建工作区失败");
    std::fs::create_dir_all(&sessions).expect("建 sessions 目录失败");
    write_workspace(&workspace, &case["workspaceFiles"]);

    let (store_ids, host_ids) = script_from_recorded(&recorded);
    // Node 的 `newSession()` 在写会话头之前先取一次 `new Date()`（会话级时间戳，不进文件），
    // 所以脚本化时钟从第 1 格起跑：第 2 次 `new Date()` 才是会话头的 createdAt。
    let clock_index = Rc::new(Cell::new(1u64));
    let clock = ScriptedClock {
        index: clock_index.clone(),
        base_ms: base,
    };

    let session_path = sessions.join("session.jsonl");
    let mut store = SessionStore::create_with(
        &session_path,
        workspace.to_str().expect("工作区不是 UTF-8"),
        &CreateOptions::default(),
        StoreEnv::new(
            Box::new(ScriptedIds { queue: store_ids }),
            Box::new(ScriptedClock {
                index: clock_index.clone(),
                base_ms: base,
            }),
        ),
    )
    .expect("建会话失败");
    // 会话设置（`newSession(workspace, { approvalMode })` 会先落一条）：
    // 从录制里原样搬过来，id / 时间戳由脚本队列提供
    let settings: Option<Value> = recorded["sessionFile"]
        .as_str()
        .unwrap_or_default()
        .lines()
        .filter(|line| !line.is_empty())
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
    // 预置历史：直接写消息条目（与录制脚本里的 `session.appendMessage` 同序）
    let history: Vec<Value> = case["history"].as_array().cloned().unwrap_or_default();
    for message in &history {
        store
            .append_message(
                &meow_session::json::JsValue::parse(&message.to_string())
                    .expect("历史消息解析失败"),
            )
            .expect("写历史消息失败");
    }
    store.flush().expect("flush 失败");

    let rounds: Vec<Value> = case["rounds"].as_array().cloned().unwrap_or_default();
    let transport = Arc::new(ReplayTransport::new(rounds));
    let client =
        Client::with_request_ids(transport.clone(), Arc::new(|| "req-contract".to_owned()));

    let provider = case["provider"].clone();
    let mut messages = vec![serde_json::json!({
        "role": "system",
        "content": case["systemPrompt"].as_str().unwrap_or_default(),
    })];
    messages.extend(history.iter().cloned());
    let entries: Vec<Value> = recorded["sessionFile"]
        .as_str()
        .unwrap_or_default()
        .lines()
        .filter(|line| !line.is_empty())
        .map(|line| serde_json::from_str(line).expect("会话行不是合法 JSON"))
        .collect();
    let plan = TurnPlan {
        session_id: entries
            .iter()
            .find(|entry| entry["type"] == "session")
            .and_then(|entry| entry["id"].as_str().map(str::to_owned))
            .expect("会话头缺 id"),
        turn_id: entries
            .iter()
            .find(|entry| entry["type"] == "turn_start")
            .and_then(|entry| entry["turnId"].as_str().map(str::to_owned))
            .expect("缺 turn_start.turnId"),
        queue_id: None,
        text: case["prompt"].as_str().unwrap_or_default().to_owned(),
        provider,
        messages,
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

    let runner = meow_core::tools_write::WriteRunner::new(&workspace);
    let mut log = SessionLog::new(&mut store);
    let mut host = TestHost {
        uuid_queue: host_ids,
        clock,
        events: Vec::new(),
        client,
        baseline: None,
    };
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
    assert!(
        host.uuid_queue.is_empty(),
        "{name} 宿主 uuid 队列没排空（剩 {} 个）",
        host.uuid_queue.len()
    );

    // ---- 出站请求逐字节（摘要请求的拼装 + 摘要插入后的消息链） ----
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
        let expected_body = normalize(&root, expected["body"].as_str().unwrap_or_default());
        if body != &expected_body {
            let actual_path = std::env::temp_dir().join(format!("{name}-{index}-actual.json"));
            std::fs::write(&actual_path, body).expect("写实际请求体失败");
            let expected_path = std::env::temp_dir().join(format!("{name}-{index}-expected.json"));
            std::fs::write(&expected_path, &expected_body).expect("写期望请求体失败");
            let offset = body
                .bytes()
                .zip(expected_body.bytes())
                .position(|(left, right)| left != right)
                .unwrap_or(body.len().min(expected_body.len()));
            let from = offset.saturating_sub(120);
            panic!(
                "{name} 第 {index} 条请求体不一致（偏移 {offset}）
实际: {}
期望: {}
文件: {} / {}",
                &body[from..body.len().min(offset + 240)],
                &expected_body[from..expected_body.len().min(offset + 240)],
                actual_path.display(),
                expected_path.display()
            );
        }
    }

    // ---- 事件逐字节 ----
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
        let actual = normalize(&root, &host.events[index]);
        if actual != *expected {
            panic!("{name} 第 {index} 条事件不一致\n期望: {expected}\n实际: {actual}");
        }
    }

    // ---- 会话文件逐字节（压缩点的条目、键序、保留段计数都在这里） ----
    let session_text = normalize(
        &root,
        &std::fs::read_to_string(&session_path).expect("读会话文件失败"),
    );
    let expected_session = normalize(&root, recorded["sessionFile"].as_str().unwrap_or_default());
    if session_text != expected_session {
        let expected_lines: Vec<&str> = expected_session.lines().collect();
        let actual_lines: Vec<&str> = session_text.lines().collect();
        for (index, line) in expected_lines.iter().enumerate() {
            let got = actual_lines.get(index).copied().unwrap_or("<缺行>");
            if got != *line {
                panic!("{name} 会话第 {index} 行不一致\n期望: {line}\n实际: {got}");
            }
        }
        panic!("{name} 会话文件行数不一致");
    }

    // ---- 消耗的时间戳与录制一致 ----
    assert_eq!(
        clock_index.get(),
        recorded["consumed"]["dates"]
            .as_u64()
            .expect("consumed.dates 不是整数"),
        "{name} 消耗的时间戳数不一致"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn compaction_turn_summarizes_and_inserts_the_summary() {
    run_case("compact-overflow");
}

#[test]
fn compaction_turn_falls_back_when_the_summary_request_fails() {
    run_case("compact-summary-fails");
}
