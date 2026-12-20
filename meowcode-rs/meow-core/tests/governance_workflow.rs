//! 回合循环 ↔ 工作流治理接线的契约（`fixtures/governance/workflow/`）。
//!
//! 用真实的 [`run_turn`] 回放一次 Node 录制的「带架构图的回合」：门禁拦截一次 `task`
//! 派发 → `admit` T1 → 两个 reviewer 子 Agent 分别关掉 G5 / G7 → run 完成。比什么：
//!
//! - **出站请求体**：每轮模型调用的 URL 与请求体原文逐字节相等 —— 包括 `admit` 之后的
//!   轮间 `[workflow]` frontier 注入（ephemeral，只进请求不进会话）；
//! - **事件序列**：`workflow_admitted` / `workflow_gate` / `workflow_roadmap` /
//!   `child_result` 以及子 Agent 事件（带 `agentId` meta）逐字节相等；
//! - **会话文件**：父会话 + 两个子会话（`sessions/subagents/<父>/<agentId>.jsonl`）
//!   整份文件逐字节相等（准入 / 门禁报告 / 子结果条目的键序都在这里）；
//! - **id / 时间戳消耗**：脚本化时钟跑完后的格数必须与录制一致（多取一次时刻就错位）。
//!
//! 录制：`node scripts/rust-governance-workflow-contract.mjs record`。

use std::cell::Cell;
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use meow_core::SessionLog;
use meow_core::governance::{Governance, GovernanceMode};
use meow_core::turn::{SubagentRoleConfig, TaskConfig, TurnHost, TurnPlan, run_turn};
use meow_events::MeowEvent;
use meow_providers::net::{
    ByteStream, Client, HttpRequest, HttpResponse, Transport, TransportError,
};
use meow_session::env::{Clock, IdSource, format_iso_millis};
use meow_session::{CreateOptions, SessionStore, StoreEnv};
use serde_json::Value;

const PARTIAL_UUID: &str = "ffffffff-0000-4000-8000-000000000000";
const STANDARD_ROLES: [&str; 7] = [
    "general",
    "explore",
    "planner",
    "implementer",
    "reviewer",
    "verifier",
    "custom",
];

fn fixture_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("fixtures")
        .join("governance")
        .join("workflow")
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
    serde_json::from_str(&text).expect("治理 fixture 不是合法 JSON")
}

fn session_lines(text: &str) -> Vec<Value> {
    text.lines()
        .filter(|line| !line.is_empty())
        .map(|line| serde_json::from_str(line).expect("会话行不是合法 JSON"))
        .collect()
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

/// 存储层 uuid 队列：条目 id 按文件顺序回放（含 partial 检查点旁路写占用的那份）。
///
/// Node 的 `newEntryId()` 是 `randomUUID().replace(/-/g, "").slice(0, 16)`：
/// 反过来把 16 码元条目 id 还原成 uuid，队列值才能与录制逐字节一致。
struct ScriptedIds {
    queue: VecDeque<String>,
}

impl IdSource for ScriptedIds {
    fn next_uuid(&mut self) -> String {
        self.queue.pop_front().expect("存储层 uuid 队列耗尽")
    }
}

/// 共享的脚本化时钟：`new Date()` 前进一格，`Date.now()` 读当前格。
#[derive(Clone)]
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
    clock: ScriptedClock,
    client: Client,
    task_config: Option<TaskConfig>,
    role_configs: HashMap<String, SubagentRoleConfig>,
    child_ids: HashMap<String, VecDeque<String>>,
    governance: Option<Governance>,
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
        self.uuid_queue.pop_front().expect("回合 uuid 队列耗尽")
    }

    fn client(&self) -> Client {
        self.client.clone()
    }

    fn task_config(&self) -> Option<TaskConfig> {
        self.task_config.clone()
    }

    fn subagent_role_config(&self, agent_type: &str) -> Option<SubagentRoleConfig> {
        self.role_configs.get(agent_type).cloned()
    }

    fn create_subagent_store(
        &mut self,
        path: &Path,
        cwd: &str,
        options: &CreateOptions,
    ) -> Result<SessionStore, String> {
        let id = options.id.clone().unwrap_or_default();
        let ids = self
            .child_ids
            .remove(&id)
            .unwrap_or_else(|| panic!("子会话 {id} 没有脚本化的 uuid 队列"));
        SessionStore::create_with(
            path,
            cwd,
            options,
            StoreEnv::new(
                Box::new(ScriptedIds { queue: ids }),
                Box::new(self.clock.clone()),
            ),
        )
        .map_err(|error| error.to_string())
    }

    fn governance(&mut self) -> Option<&mut Governance> {
        self.governance.as_mut()
    }
}

fn is_text_assistant(entry: &Value) -> bool {
    entry["type"] == "message"
        && entry["message"]["role"] == "assistant"
        && entry["message"]["content"]
            .as_str()
            .is_some_and(|content| !content.is_empty())
}

fn entry_uuid(id: &str) -> String {
    format!(
        "{}-{}-{}-8000-000000000000",
        &id[0..8],
        &id[8..12],
        &id[12..16]
    )
}

/// 一个会话文件的存储层 uuid 队列（头部 id 由 `CreateOptions` 提供时跳过）。
fn store_ids(lines: &[Value], header_from_options: bool) -> VecDeque<String> {
    let mut ids = VecDeque::new();
    for entry in lines {
        // 半截回答检查点每次旁路写消耗一个 `randomUUID()`，值不进会话文件。
        if is_text_assistant(entry) {
            ids.push_back(PARTIAL_UUID.to_owned());
        }
        let id = entry["id"].as_str().expect("条目缺 id");
        if entry["type"] == "session" && header_from_options {
            continue;
        }
        ids.push_back(if entry["type"] == "session" {
            id.to_owned()
        } else {
            entry_uuid(id)
        });
    }
    ids
}

/// 回合级 uuid（roundId / agentId / 子回合 turnId）：从录制里按调用顺序挑出来。
///
/// 录制里还有 trace span 与旁路写的 uuid；它们不在这里，也不该被宿主消耗。
fn host_ids(recorded: &Value) -> VecDeque<String> {
    let events: Vec<Value> = recorded["events"]
        .as_array()
        .expect("events 不是数组")
        .iter()
        .filter_map(|event| event.as_str())
        .map(|event| serde_json::from_str(event).expect("事件不是 JSON"))
        .collect();
    let mut meaningful = std::collections::HashSet::new();
    for event in &events {
        if event["type"] == "usage" {
            if let Some(round_id) = event["roundId"].as_str() {
                meaningful.insert(round_id.to_owned());
            }
        }
        if event["type"] == "subagent_started" {
            if let Some(agent_id) = event["agentId"].as_str() {
                meaningful.insert(agent_id.to_owned());
            }
        }
    }
    for child in recorded["subagentSessions"]
        .as_array()
        .expect("subagentSessions 不是数组")
    {
        for entry in session_lines(child["content"].as_str().expect("子会话不是字符串")) {
            if entry["type"] == "turn_start" {
                if let Some(turn_id) = entry["turnId"].as_str() {
                    meaningful.insert(turn_id.to_owned());
                }
            }
        }
    }
    recorded["uuids"]
        .as_array()
        .expect("uuids 不是数组")
        .iter()
        .filter_map(Value::as_str)
        .filter(|uuid| meaningful.contains(*uuid))
        .map(str::to_owned)
        .collect()
}

/// 子 Agent 的装配（系统提示词 / 工具目录 / provider / 审批模式）从录制的子请求里取。
fn role_configs(recorded: &Value, case: &Value) -> HashMap<String, SubagentRoleConfig> {
    let provider = case["provider"].clone();
    let mut configs = HashMap::new();
    for child in recorded["subagentSessions"]
        .as_array()
        .expect("subagentSessions 不是数组")
    {
        let agent_type = child["agentType"].as_str().expect("子会话缺 agentType");
        let agent_id = child["id"].as_str().expect("子会话缺 id");
        let lines = session_lines(child["content"].as_str().expect("子会话不是字符串"));
        let approval_mode = lines
            .iter()
            .find(|entry| entry["type"] == "session_settings")
            .and_then(|entry| entry["approvalMode"].as_str())
            .unwrap_or("auto")
            .to_owned();
        let request = recorded["requests"]
            .as_array()
            .expect("requests 不是数组")
            .iter()
            .filter(|request| request["agentId"].as_str() == Some(agent_id))
            .find_map(|request| {
                let body: Value = serde_json::from_str(request["body"].as_str()?).ok()?;
                let system = body["messages"][0]["content"].as_str()?.to_owned();
                Some((system, body["tools"].clone()))
            })
            .unwrap_or_else(|| panic!("没有 {agent_type} 子会话的模型请求"));
        configs.insert(
            agent_type.to_owned(),
            SubagentRoleConfig {
                provider: provider.clone(),
                system_prompt: request.0,
                tools: request.1.as_array().cloned().unwrap_or_default(),
                approval_mode,
                deny_host_writes: false,
            },
        );
    }
    configs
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
        "meow-governance-workflow-{name}-{}",
        std::process::id()
    ));
    let workspace = root.join("workspace");
    let sessions = root.join("sessions");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&workspace).expect("建工作区失败");
    std::fs::create_dir_all(&sessions).expect("建 sessions 目录失败");
    write_workspace(&workspace, &case["workspaceFiles"]);

    let parent_text = recorded["sessionFile"]
        .as_str()
        .expect("sessionFile 不是字符串");
    let parent_lines = session_lines(parent_text);
    let parent_session_id = parent_lines[0]["id"]
        .as_str()
        .expect("父会话缺 id")
        .to_owned();
    let parent_turn_id = parent_lines
        .iter()
        .find(|entry| entry["type"] == "turn_start")
        .and_then(|entry| entry["turnId"].as_str())
        .expect("父会话缺 turn_start.turnId")
        .to_owned();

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
            Box::new(ScriptedIds {
                queue: store_ids(&parent_lines, false),
            }),
            Box::new(clock.clone()),
        ),
    )
    .expect("建会话失败");
    // 会话设置（`newSession(workspace, { approvalMode })` 先落一条）与标题：原样搬录制。
    let settings = parent_lines
        .iter()
        .find(|entry| entry["type"] == "session_settings")
        .expect("父会话缺 session_settings");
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
    store
        .append_title(case["title"].as_str().unwrap_or_default())
        .expect("写标题失败");
    store.flush().expect("flush 失败");

    let rounds: Vec<Vec<Value>> = case["rounds"]
        .as_array()
        .expect("rounds 不是数组")
        .iter()
        .map(|round| round.as_array().cloned().unwrap_or_default())
        .collect();
    let transport = Arc::new(ReplayTransport::new(rounds));
    let client =
        Client::with_request_ids(transport.clone(), Arc::new(|| "req-contract".to_owned()));

    let provider = case["provider"].clone();
    let plan = TurnPlan {
        session_id: parent_session_id.clone(),
        turn_id: parent_turn_id,
        queue_id: None,
        text: case["prompt"].as_str().unwrap_or_default().to_owned(),
        provider: provider.clone(),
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

    let mut child_ids = HashMap::new();
    for child in recorded["subagentSessions"]
        .as_array()
        .expect("subagentSessions 不是数组")
    {
        let id = child["id"].as_str().expect("子会话缺 id").to_owned();
        let lines = session_lines(child["content"].as_str().expect("子会话不是字符串"));
        child_ids.insert(id, store_ids(&lines, true));
    }

    let governance = Governance::with_harness(GovernanceMode::Always, "chat", &case["harness"]);
    let mut host = TestHost {
        events: Vec::new(),
        uuid_queue: host_ids(&recorded),
        clock,
        client,
        task_config: Some(TaskConfig {
            profile_name: "标准 Agent".to_owned(),
            max_foreground: 3,
            budget: 8,
            max_depth: 2,
            depth: 0,
            sessions_dir: sessions.to_string_lossy().into_owned(),
            trace_id: parent_session_id.clone(),
            allowed_roles: STANDARD_ROLES
                .iter()
                .map(|role| (*role).to_owned())
                .collect(),
            plan_steps: Vec::new(),
        }),
        role_configs: role_configs(&recorded, case),
        child_ids,
        governance: Some(governance),
    };

    // 本用例没有真实工具执行：root 只调用 task / admit，子 Agent 只交报告。
    struct NoTools;
    impl meow_core::tools::ToolRunner for NoTools {
        fn execute(&self, call: &meow_core::tools::ToolCallInput) -> meow_core::tools::ToolOutcome {
            panic!("用例不应执行工具：{}", call.name)
        }
    }

    let mut log = SessionLog::new(&mut store);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("建 tokio runtime 失败");
    let outcome = runtime.block_on(run_turn(&mut host, &mut log, &NoTools, &plan));
    assert_eq!(
        outcome.status, "completed",
        "{name} 回合失败：{:?}",
        outcome.error
    );

    // ---- 出站请求逐字节（frontier 注入在这里） ----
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
            normalize(url, &root),
            normalize(expected["url"].as_str().unwrap_or_default(), &root),
            "{name} 第 {index} 条 URL"
        );
        let expected_body = normalize(expected["body"].as_str().unwrap_or_default(), &root);
        if body != &expected_body {
            let expected_value: Value = serde_json::from_str(&expected_body).expect("录制请求体");
            let actual_value: Value = serde_json::from_str(body).expect("实际请求体");
            let expected_messages = expected_value["messages"].as_array().cloned();
            let actual_messages = actual_value["messages"].as_array().cloned();
            if let (Some(expected_messages), Some(actual_messages)) =
                (expected_messages, actual_messages)
            {
                for (offset, (expected, actual)) in expected_messages
                    .iter()
                    .zip(actual_messages.iter())
                    .enumerate()
                {
                    if expected != actual {
                        panic!(
                            "{name} 第 {index} 条请求体第 {offset} 条消息不一致\n期望: {expected}\n实际: {actual}"
                        );
                    }
                }
                panic!(
                    "{name} 第 {index} 条请求体消息条数不一致：{} vs {}",
                    expected_messages.len(),
                    actual_messages.len()
                );
            }
            panic!("{name} 第 {index} 条请求体不一致");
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
        let actual = normalize(&host.events[index], &root);
        if actual != *expected {
            panic!("{name} 第 {index} 条事件不一致\n期望: {expected}\n实际: {actual}");
        }
    }

    // ---- 父会话 + 子会话逐字节 ----
    assert_session(
        name,
        &session_path,
        &root,
        recorded["sessionFile"].as_str().unwrap_or_default(),
    );
    for child in recorded["subagentSessions"]
        .as_array()
        .expect("subagentSessions 不是数组")
    {
        let id = child["id"].as_str().expect("子会话缺 id");
        let path = sessions
            .join("subagents")
            .join(&parent_session_id)
            .join(format!("{id}.jsonl"));
        assert_session(
            name,
            &path,
            &root,
            child["content"].as_str().unwrap_or_default(),
        );
    }

    // ---- 脚本化时钟 / uuid 的消耗与录制一致 ----
    assert_eq!(
        clock_index.get(),
        recorded["consumed"]["dates"]
            .as_u64()
            .expect("consumed.dates 不是整数"),
        "{name} 消耗的时间戳数不一致"
    );
    assert!(
        host.uuid_queue.is_empty(),
        "{name} 宿主 uuid 队列还剩 {} 个",
        host.uuid_queue.len()
    );
    let _ = std::fs::remove_dir_all(&root);
}

fn assert_session(name: &str, path: &Path, root: &Path, expected: &str) {
    let actual = normalize(
        &std::fs::read_to_string(path)
            .unwrap_or_else(|error| panic!("读不到会话 {}：{error}", path.display())),
        root,
    );
    let expected = normalize(expected, root);
    if actual == expected {
        return;
    }
    let expected_lines: Vec<&str> = expected.lines().collect();
    let actual_lines: Vec<&str> = actual.lines().collect();
    for (index, line) in expected_lines.iter().enumerate() {
        let got = actual_lines.get(index).copied().unwrap_or("<缺行>");
        if got != *line {
            panic!(
                "{name} 会话 {} 第 {index} 行不一致\n期望: {line}\n实际: {got}",
                path.display()
            );
        }
    }
    panic!(
        "{name} 会话 {} 行数不一致：{} vs {}",
        path.display(),
        expected_lines.len(),
        actual_lines.len()
    );
}

#[test]
fn governance_blocks_admits_and_closes_child_gates() {
    run_case("gated-turn");
}
