//! MCP 工具进回合：连接 / 注册 / 可见清单 / 路由 / 断连文案。
//!
//! 录制：`node scripts/rust-turn-mcp-contract.mjs record`
//! → `meowcode-rs/fixtures/turn-mcp/node/<name>.json`（真实 `McpManager` + 真实
//! `AgentRuntime` + `fixtures/turn-mcp/fake-mcp-server.mjs`）。
//!
//! - `mcp-call`：整条回合逐字节（事件帧、两次请求体、工作区）——模型调用
//!   `mcp__fake__echo`，回执 `echo:hello` 进第二次请求。
//! - `mcp-deferred`：可见清单的时序——未提升时 `tools` 段没有 MCP 工具，`tool_search`
//!   命中后下一次请求才追加；两次请求的 `tools` 段逐字节比。
//! - `mcp-disconnected`：`dispose()` 后工具被摘掉并记进 retired；模型侧文案与
//!   manager 级的 `not connected` 文案都与录制一致。

use std::cell::RefCell;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use futures_util::stream;
use meow_core::tools::{ToolCallInput, ToolRunner};
use meow_core::turn::TurnPlan;
use meow_mcp::config::McpServerConfig;
use meow_providers::net::{
    ByteStream, Client, HttpRequest, HttpResponse, Transport, TransportError,
};
use meow_server::events::EventHub;
use meow_server::mcp_tools::McpTools;
use meow_server::turn_host::{AbortFlag, HostSession, HostToolRunner, ServerTurnHost, TurnClock};
use meow_session::{Clock, CreateOptions, IdSource, StoreEnv};
use serde_json::{Value, json};

// ---------------------------------------------------------------------------
// fixture 读取
// ---------------------------------------------------------------------------

fn fixtures_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../fixtures")
}

fn fake_server() -> PathBuf {
    fixtures_dir().join("turn-mcp").join("fake-mcp-server.mjs")
}

fn node_bin() -> String {
    std::env::var("NODE").unwrap_or_else(|_| "node".to_owned())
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

/// 起一个真实的 `McpTools`：连 `fixtures/turn-mcp/fake-mcp-server.mjs`。
fn start_mcp(home: &Path) -> McpTools {
    let config = json!({
        "command": node_bin(),
        "args": [fake_server().to_string_lossy()],
        "timeoutMs": 20_000,
    });
    McpTools::start(
        vec![("fake".to_owned(), McpServerConfig::from_value(config))],
        home,
    )
    .expect("MCP 连接失败")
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

struct ScriptedIds {
    queue: VecDeque<String>,
}

impl IdSource for ScriptedIds {
    fn next_uuid(&mut self) -> String {
        self.queue.pop_front().expect("存储层 uuid 队列耗尽")
    }
}

struct StoreClock {
    dates: VecDeque<String>,
}

impl Clock for StoreClock {
    fn now_iso(&mut self) -> String {
        self.dates.pop_front().expect("存储层时间戳队列耗尽")
    }
}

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
/// 与 `meow-server/tests/turn_tools.rs` 同一套推导。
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

    let mut deltas_per_round: Vec<u64> = vec![0];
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

fn expected_event(recorded: &Value, kind: &str) -> Value {
    recorded["events"]
        .as_array()
        .expect("events 不是数组")
        .iter()
        .map(|event| serde_json::from_str::<Value>(event.as_str().unwrap_or_default()).unwrap())
        .find(|event| event["type"] == kind)
        .unwrap_or_else(|| panic!("录制里没有 {kind} 事件"))
}

/// 内置工具表按 `cases.json` 的 `tools` 白名单过滤（顺序 = `toolDefinitions`）。
fn builtin_tools(case: &Value) -> Vec<Value> {
    let allowed: Vec<&str> = case["tools"]
        .as_array()
        .expect("tools 不是数组")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    meow_tools::tool_definitions()
        .as_array()
        .expect("toolDefinitions 不是数组")
        .iter()
        .filter(|definition| {
            definition["function"]["name"]
                .as_str()
                .is_some_and(|name| allowed.contains(&name))
        })
        .cloned()
        .collect()
}

// ---------------------------------------------------------------------------
// mcp-call：整条回合
// ---------------------------------------------------------------------------

#[tokio::test]
async fn mcp_tool_call_turn_matches_the_recorded_frames_and_requests() {
    let dir = fixtures_dir().join("turn-mcp");
    let cases = load_json(&dir.join("cases.json"));
    let case = case_of(&cases, "mcp-call");
    let recorded = load_json(&dir.join("node").join("mcp-call.json"));
    let (store_ids, store_dates, round_ids, ms) = script_from_recorded(&recorded);
    let ended_at = expected_event(&recorded, "turn_complete")["endedAt"]
        .as_str()
        .expect("turn_complete 缺 endedAt")
        .to_owned();

    let root =
        std::env::temp_dir().join(format!("meow-server-turn-mcp-call-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let workspace = root.join("workspace");
    let home = root.join("home");
    std::fs::create_dir_all(&workspace).expect("建工作区失败");
    std::fs::create_dir_all(&home).expect("建 home 失败");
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
    let mcp = start_mcp(&home);
    assert!(mcp.promote("mcp__fake__echo"), "录制里该工具已提升");
    let mut host = ServerTurnHost::with_client(hub.clone(), client)
        .with_clock(Box::new(HostClock {
            ms: RefCell::new(ms),
            iso: VecDeque::from(vec![ended_at]),
        }))
        .with_ids(Box::new(ScriptedIds { queue: round_ids }))
        .with_trace_id(recorded["traceId"].as_str().unwrap_or_default())
        .with_mcp(mcp);

    let entries = session_lines(
        recorded["sessionFile"]
            .as_str()
            .expect("sessionFile 不是字符串"),
    );
    let turn_id = entries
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
        tools: host.tools(builtin_tools(&case)),
        approval_mode: "auto".to_owned(),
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
    assert_eq!(frames.len(), expected.len(), "帧数不一致");
    for (index, (actual, want)) in frames.iter().zip(&expected).enumerate() {
        assert_eq!(actual, want, "第 {} 帧与录制不一致", index + 1);
    }

    let requests: Vec<String> = recorded["requests"]
        .as_array()
        .expect("requests 不是数组")
        .iter()
        .map(|request| request["body"].as_str().expect("请求缺 body").to_owned())
        .collect();
    let actual_requests = transport.requests();
    assert_eq!(actual_requests.len(), requests.len(), "请求数不一致");
    for (index, (actual, want)) in actual_requests.iter().zip(&requests).enumerate() {
        assert_eq!(actual, want, "第 {} 次请求体与录制不一致", index + 1);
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
            "{file} 内容变了"
        );
    }
    std::fs::remove_dir_all(&root).ok();
}

// ---------------------------------------------------------------------------
// mcp-deferred：可见清单的时序
// ---------------------------------------------------------------------------

#[tokio::test]
async fn mcp_tools_enter_the_visible_list_only_after_tool_search() {
    let dir = fixtures_dir().join("turn-mcp");
    let cases = load_json(&dir.join("cases.json"));
    let case = case_of(&cases, "mcp-deferred");
    let recorded = load_json(&dir.join("node").join("mcp-deferred.json"));

    let root = std::env::temp_dir().join(format!(
        "meow-server-turn-mcp-deferred-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    let workspace = root.join("workspace");
    let home = root.join("home");
    std::fs::create_dir_all(&workspace).expect("建工作区失败");
    std::fs::create_dir_all(&home).expect("建 home 失败");

    let mcp = start_mcp(&home);
    let host = ServerTurnHost::with_client(
        Arc::new(EventHub::new()),
        Client::new(Arc::new(ReplayTransport::new(Vec::new()))),
    )
    .with_mcp(mcp);
    let base = builtin_tools(&case);
    let name = "mcp__fake__echo";

    let request_tools = |index: usize| -> String {
        let body: Value = serde_json::from_str(
            recorded["requests"][index]["body"]
                .as_str()
                .expect("请求缺 body"),
        )
        .expect("请求体不是 JSON");
        serde_json::to_string(&body["tools"]).expect("tools 可序列化")
    };

    assert_eq!(
        serde_json::to_string(&host.tools(base.clone())).expect("tools 可序列化"),
        request_tools(0),
        "未提升时 MCP 工具不该进 tools 段"
    );
    // deferred 名单在第一次算可见清单时建立（`listDynamicToolDefinitions`）。
    assert!(host.mcp().expect("MCP 已接").is_deferred(name));

    let runner = host.runner(&workspace, "auto");
    let call = ToolCallInput {
        id: "call_search".to_owned(),
        name: "tool_search".to_owned(),
        arguments: json!({ "query": "echo" }).to_string(),
    };
    let outcome = runner.execute(&call);
    assert!(outcome.ok);
    assert_eq!(
        outcome.output,
        expected_event(&recorded, "tool_output")["output"]
            .as_str()
            .expect("tool_output 缺 output"),
        "tool_search 的提升回执与录制不一致"
    );
    assert_eq!(
        serde_json::to_string(&host.tools(base)).expect("tools 可序列化"),
        request_tools(1),
        "提升之后下一次请求的 tools 段应追加 MCP 工具"
    );
    // 提升后第一次重算清单时把它移出 deferred（`listDynamicToolDefinitions` 的清理分支）。
    assert!(!host.mcp().expect("MCP 已接").is_deferred(name));
    std::fs::remove_dir_all(&root).ok();
}

// ---------------------------------------------------------------------------
// mcp-disconnected：摘工具与两条失败文案
// ---------------------------------------------------------------------------

#[test]
fn disconnected_server_unregisters_tools_and_keeps_the_recorded_text() {
    let dir = fixtures_dir().join("turn-mcp");
    let recorded = load_json(&dir.join("node").join("mcp-disconnected.json"));
    let mcp_record = &recorded["mcp"];

    let root = std::env::temp_dir().join(format!(
        "meow-server-turn-mcp-disconnected-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    let workspace = root.join("workspace");
    let home = root.join("home");
    std::fs::create_dir_all(&workspace).expect("建工作区失败");
    std::fs::create_dir_all(&home).expect("建 home 失败");

    let mcp = start_mcp(&home);
    assert_eq!(&mcp.statuses(), &mcp_record["statusesBefore"]);
    assert!(mcp.promote("mcp__fake__echo"));
    assert_eq!(
        json!(mcp.definitions()),
        mcp_record["toolsBefore"],
        "注册后的可见定义与录制不一致"
    );
    assert_eq!(
        mcp.tool_names(),
        vec![
            "mcp__fake__echo".to_owned(),
            "mcp__fake__read_note".to_owned()
        ]
    );

    mcp.dispose();
    assert_eq!(&mcp.live_statuses(), &mcp_record["statusesAfter"]);
    assert_eq!(json!(mcp.definitions()), mcp_record["toolsAfter"]);
    assert!(mcp.is_retired("mcp__fake__echo"));

    let raw = mcp.call_server("fake", "echo", json!({ "msg": "hello" }));
    assert_eq!(
        raw.output(),
        mcp_record["notConnected"]["output"].as_str().unwrap()
    );
    assert!(!raw.ok());

    let runner = HostToolRunner::new(&workspace, "auto", AbortFlag::new()).with_mcp(Arc::new(mcp));
    let outcome = runner.execute(&ToolCallInput {
        id: "call_mcp".to_owned(),
        name: "mcp__fake__echo".to_owned(),
        arguments: json!({ "msg": "hello" }).to_string(),
    });
    assert!(!outcome.ok);
    assert_eq!(
        outcome.output,
        mcp_record["retired"]["output"].as_str().unwrap(),
        "断连后的模型侧文案与录制不一致"
    );
    std::fs::remove_dir_all(&root).ok();
}

// ---------------------------------------------------------------------------
// 只读拦截 / 并发契约 / 配置入口
// ---------------------------------------------------------------------------

#[test]
fn read_only_blocks_every_mcp_tool_before_it_reaches_the_server() {
    let root = std::env::temp_dir().join(format!(
        "meow-server-turn-mcp-read-only-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    let workspace = root.join("workspace");
    let home = root.join("home");
    std::fs::create_dir_all(&workspace).expect("建工作区失败");
    std::fs::create_dir_all(&home).expect("建 home 失败");

    let mcp = start_mcp(&home);
    assert!(mcp.promote("mcp__fake__echo"));
    // readOnlyHint 只影响并发资格，不影响只读模式的拦截。
    assert!(!mcp.is_parallel_safe("mcp__fake__echo"));
    assert!(mcp.is_parallel_safe("mcp__fake__read_note"));
    assert_eq!(mcp.requires_approval("mcp__fake__echo"), Some(false));

    let runner =
        HostToolRunner::new(&workspace, "read-only", AbortFlag::new()).with_mcp(Arc::new(mcp));
    for name in ["mcp__fake__echo", "mcp__fake__read_note"] {
        let outcome = runner.execute(&ToolCallInput {
            id: "call_mcp".to_owned(),
            name: name.to_owned(),
            arguments: json!({ "msg": "hello" }).to_string(),
        });
        assert!(!outcome.ok);
        assert_eq!(
            outcome.output,
            format!("Tool {name} blocked: the session is in read-only mode.")
        );
    }
    std::fs::remove_dir_all(&root).ok();
}

#[test]
fn mcp_config_file_connects_and_registers_at_host_startup() {
    let root = std::env::temp_dir().join(format!(
        "meow-server-turn-mcp-config-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    let workspace = root.join("workspace");
    let home = root.join("home");
    std::fs::create_dir_all(workspace.join(".meowcode")).expect("建 workspace 失败");
    std::fs::create_dir_all(&home).expect("建 home 失败");
    let config = json!({
        "mcpServers": {
            "fake": {
                "command": node_bin(),
                "args": [fake_server().to_string_lossy()],
                "timeoutMs": 20_000,
            }
        }
    });
    std::fs::write(
        workspace.join(".meowcode").join("mcp.json"),
        config.to_string(),
    )
    .expect("写 mcp.json 失败");

    let host = ServerTurnHost::with_client(
        Arc::new(EventHub::new()),
        Client::new(Arc::new(ReplayTransport::new(Vec::new()))),
    )
    .with_mcp_config(&workspace, &home)
    .expect("MCP 启动失败");
    let mcp = host.mcp().expect("MCP 已接");
    assert_eq!(
        mcp.tool_names(),
        vec![
            "mcp__fake__echo".to_owned(),
            "mcp__fake__read_note".to_owned()
        ]
    );
    assert_eq!(
        mcp.statuses()["fake"]["status"].as_str(),
        Some("ready"),
        "server 没有连上"
    );
    // 默认 deferred：启动后可见清单为空，tool_search 才有。
    assert!(host.tools(Vec::new()).is_empty());
    assert!(mcp.is_deferred("mcp__fake__echo"));
    std::fs::remove_dir_all(&root).ok();
}
