//! `task` 生产装配端到端：
//!
//! 1. 桩模型回合里主模型调用 `task`（`agent_type: "reviewer"`）→ 子会话文件按 Node 的
//!    `<sessionsDir>/subagents/<parentSessionId>/<agentId>.jsonl` 落盘，回执是
//!    `Subagent report: … [agent id: …] … Foreground subagents running: …` 的形状；
//! 2. `POST /review/start` 成功路径：拼好的审查 prompt 交给 reviewer 子 Agent，
//!    响应体是 Node `reviewChanges` 的 `{ ok, output }`。
//!
//! 桩：回合内用进程内 `Transport` 回放 SSE；`/review/start` 走真实 HTTP 传输，所以起一个
//! 最小 TCP provider（与 `tests/prompt.rs` 的桩同构）。

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use futures_util::stream;
use http_body_util::BodyExt;
use meow_core::turn::TurnPlan;
use meow_providers::net::{
    ByteStream, Client, HttpRequest, HttpResponse, Transport, TransportError,
};
use meow_server::config::Config;
use meow_server::events::EventHub;
use meow_server::task_runtime::{production, task_tool_definition};
use meow_server::turn_host::{HostSession, ServerTurnHost};
use meow_session::{CreateOptions, IdSource, SessionStore};
use serde_json::{Value, json};
use tower::ServiceExt;

/// 同一测试二进制里的两个用例共享进程级 env / provider 注册表：串行执行。
static ENV_LOCK: Mutex<()> = Mutex::new(());

const TOKEN: &str = "task-runtime-test-token";

// ---------------------------------------------------------------------------
// 桩传输（回合内）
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

/// 递增的 UUID 形状 id（`randomUUID()` 的桩）。
struct SeqIds {
    next: AtomicUsize,
}

impl Default for SeqIds {
    fn default() -> Self {
        Self {
            next: AtomicUsize::new(1),
        }
    }
}

impl IdSource for SeqIds {
    fn next_uuid(&mut self) -> String {
        let value = self.next.fetch_add(1, Ordering::SeqCst);
        format!("00000000-0000-4000-8000-{value:012x}")
    }
}

fn text_round(text: &str) -> Vec<Value> {
    vec![
        json!({"choices": [{"delta": {"role": "assistant", "content": text}}]}),
        json!({
            "choices": [{"delta": {}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}
        }),
    ]
}

fn task_call_round(arguments: Value) -> Vec<Value> {
    vec![
        json!({"choices": [{"delta": {"role": "assistant", "content": "Delegating."}}]}),
        json!({"choices": [{"delta": {"tool_calls": [{
            "index": 0,
            "id": "call_task",
            "type": "function",
            "function": {"name": "task", "arguments": arguments.to_string()}
        }]}}]}),
        json!({
            "choices": [{"delta": {}, "finish_reason": "tool_calls"}],
            "usage": {"prompt_tokens": 40, "completion_tokens": 8, "total_tokens": 48}
        }),
    ]
}

fn published_payloads(hub: &EventHub) -> Vec<Value> {
    hub.subscribe()
        .replay
        .iter()
        .filter_map(|frame| {
            let text = frame.frame.to_string();
            let data = text.lines().nth(1)?.strip_prefix("data: ")?;
            serde_json::from_str(data).ok()
        })
        .collect()
}

// ---------------------------------------------------------------------------
// HTTP provider 桩（`/review/start`）
// ---------------------------------------------------------------------------

fn start_provider(reply: Vec<Value>) -> (u16, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind the stub provider");
    let port = listener.local_addr().expect("stub provider address").port();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let captured = requests.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { continue };
            let captured = captured.clone();
            let reply = reply.clone();
            std::thread::spawn(move || serve_provider(stream, captured, reply));
        }
    });
    (port, requests)
}

fn serve_provider(mut stream: TcpStream, requests: Arc<Mutex<Vec<String>>>, reply: Vec<Value>) {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 8192];
    let head_end = loop {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => return,
            Ok(read) => buffer.extend_from_slice(&chunk[..read]),
        }
        if let Some(index) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            break index;
        }
    };
    let head = String::from_utf8_lossy(&buffer[..head_end]).to_lowercase();
    let length: usize = head
        .lines()
        .find_map(|line| line.strip_prefix("content-length:"))
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or(0);
    while buffer.len() < head_end + 4 + length {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(read) => buffer.extend_from_slice(&chunk[..read]),
        }
    }
    let body = String::from_utf8_lossy(&buffer[head_end + 4..]).into_owned();
    requests.lock().expect("requests mutex").push(body);

    let frames = sse_bytes(&reply);
    let head = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncache-control: no-cache\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        frames.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(&frames);
    let _ = stream.flush();
}

// ---------------------------------------------------------------------------
// 临时目录 / 会话 / git
// ---------------------------------------------------------------------------

fn temp_root(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "meow-server-task-runtime-it-{}-{name}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("create temp root");
    root
}

fn seed_session(sessions: &Path, cwd: &Path) -> PathBuf {
    std::fs::create_dir_all(sessions).expect("create sessions");
    let file = sessions.join("current.jsonl");
    let mut store = SessionStore::create(&file, &cwd.to_string_lossy(), &CreateOptions::default())
        .expect("create session");
    store.flush().expect("flush");
    store.close().expect("close");
    meow_store::session_state::SessionStateStore::new(sessions)
        .remember_active_session(&file)
        .expect("write state.json");
    file
}

fn git(cwd: &Path, args: &[&str]) {
    let output = std::process::Command::new("git")
        .arg("--no-pager")
        .arg("-c")
        .arg("core.quotepath=false")
        .args(args)
        .current_dir(cwd)
        .output()
        .expect("git runs");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn repo_with_changes(root: &Path) -> PathBuf {
    let repo = root.join("repo");
    std::fs::create_dir_all(&repo).expect("create repo");
    git(&repo, &["init", "-q", "-b", "main", "."]);
    std::fs::write(repo.join("tracked.txt"), "one\n").expect("seed tracked.txt");
    git(&repo, &["add", "tracked.txt"]);
    std::fs::write(repo.join("tracked.txt"), "one\ntwo\n").expect("edit tracked.txt");
    repo
}

fn app(root: &Path) -> meow_server::App {
    meow_server::build(&Config {
        token: TOKEN.to_owned(),
        port: 0,
        sessions_dir: root.join("sessions"),
        version: "test".to_owned(),
        workspace: root.join("workspace"),
        home_dir: root.join("home"),
    })
}

fn stub_provider_json() -> Value {
    json!({
        "id": "p",
        "name": "Stub",
        "protocol": "openai-chat-completions",
        "baseUrl": "http://127.0.0.1:9/v1",
        "apiKey": "k",
        "model": "m",
        "contextWindow": 128000,
        "maxTokens": 4096,
    })
}

// ---------------------------------------------------------------------------
// 1. 桩模型回合：模型调 task → 子会话 + 回执
// ---------------------------------------------------------------------------

// 同一进程里两条用例都改进程 env，串行锁必须跨越 await（测试专用，不是生产锁序）
#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn task_turn_writes_the_subagent_session_and_returns_the_receipt_shape() {
    let _guard = ENV_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let root = temp_root("turn");
    let workspace = root.join("workspace");
    let sessions = root.join("sessions");
    std::fs::create_dir_all(&workspace).expect("create workspace");
    std::fs::create_dir_all(&sessions).expect("create sessions");
    let session_path = sessions.join("current.jsonl");
    let mut session = HostSession::create(&session_path, &workspace.to_string_lossy())
        .expect("create parent session");
    let parent_id = session.id().expect("parent id");
    let provider = stub_provider_json();

    let task = production(session.store(), &sessions, provider.clone());
    let tools = vec![task_tool_definition(&task)];

    let child_report = "No blocking issues found.\n\n```json\n{\"status\":\"completed\",\"summary\":\"Reviewed the diff.\",\"checked\":[\"src/lib.rs:1\"],\"findings\":[]}\n```";
    let transport = Arc::new(ReplayTransport::new(vec![
        task_call_round(json!({
            "description": "Review the change",
            "prompt": "Review src/lib.rs and report defects.",
            "agent_type": "reviewer"
        })),
        text_round(child_report),
        text_round("Done."),
    ]));
    let hub = Arc::new(EventHub::new());
    let transport_for_host: Arc<dyn Transport> = transport.clone();
    let mut host = ServerTurnHost::with_client(hub.clone(), Client::new(transport_for_host))
        .with_ids(Box::new(SeqIds::default()))
        .with_task_runtime(task)
        .with_trace_id("trace-task-turn");

    let plan = TurnPlan {
        session_id: parent_id.clone(),
        turn_id: "turn-1".to_owned(),
        queue_id: None,
        text: "Please review the change.".to_owned(),
        provider,
        messages: vec![json!({"role": "system", "content": "You are the main agent."})],
        tools,
        approval_mode: "auto".to_owned(),
        workspace: Some(workspace.to_string_lossy().into_owned()),
        images: Vec::new(),
        documents: Vec::new(),
    };
    let runner = host.runner(&workspace, "auto");
    let outcome = session.run_turn(&mut host, &runner, &plan).await;
    assert_eq!(outcome.status, "completed", "{:?}", outcome.error);
    session.close().expect("close parent session");

    // 子会话落在 <sessions>/subagents/<parentId>/<agentId>.jsonl
    let child_dir = sessions.join("subagents").join(&parent_id);
    let files: Vec<PathBuf> = std::fs::read_dir(&child_dir)
        .expect("subagent dir")
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| path.extension().and_then(|value| value.to_str()) == Some("jsonl"))
        .collect();
    assert_eq!(files.len(), 1, "exactly one subagent transcript");
    let child_id = files[0]
        .file_stem()
        .and_then(|value| value.to_str())
        .expect("child id")
        .to_owned();
    assert_eq!(child_id.len(), 36, "agent id is a UUID");

    let content = std::fs::read_to_string(&files[0]).expect("read child session");
    let entries: Vec<Value> = content
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).expect("child line is JSON"))
        .collect();
    let header = &entries[0];
    assert_eq!(header["type"], "session");
    assert_eq!(header["id"], child_id.as_str());
    assert_eq!(header["agentKind"], "subagent");
    assert_eq!(header["agentType"], "reviewer");
    assert_eq!(header["parentSessionId"], parent_id.as_str());
    let settings = entries
        .iter()
        .find(|entry| entry["type"] == "session_settings")
        .expect("child session_settings");
    assert_eq!(settings["approvalMode"], "read-only");
    assert_eq!(settings["providerId"], "p");
    assert_eq!(settings["model"], "m");
    let title = entries
        .iter()
        .find(|entry| entry["type"] == "title")
        .expect("child title");
    assert_eq!(title["title"], "Review the change");
    let child_user = entries
        .iter()
        .find(|entry| entry["type"] == "message" && entry["message"]["role"] == "user")
        .expect("child user message");
    assert_eq!(
        child_user["message"]["content"],
        "Review src/lib.rs and report defects."
    );

    // 回执形状：`Subagent report: …` + `[agent id: …]` + 并发提示。
    let payloads = published_payloads(&hub);
    assert!(
        payloads
            .iter()
            .any(|event| event["type"] == "subagent_started"
                && event["agentId"] == child_id.as_str()),
        "subagent_started 事件缺失: {payloads:?}"
    );
    assert!(
        payloads
            .iter()
            .any(|event| event["type"] == "subagent_completed"
                && event["agentId"] == child_id.as_str()),
        "subagent_completed 事件缺失"
    );
    let output = payloads
        .iter()
        .find(|event| event["type"] == "tool_output" && event["callId"] == "call_task")
        .and_then(|event| event["output"].as_str())
        .expect("task tool_output");
    assert!(output.starts_with("Subagent report:"), "{output}");
    assert!(output.contains("No blocking issues found."), "{output}");
    assert!(
        output.contains(&format!("[agent id: {child_id}]")),
        "{output}"
    );
    assert!(
        output.contains("Foreground subagents running: 0/")
            && output.contains("(1 started this turn)"),
        "{output}"
    );
    assert!(!output.contains("Unknown tool"), "{output}");

    // 子回合的模型请求：reviewer 系统提示词 + 审查 prompt。
    let requests = transport.requests();
    assert_eq!(requests.len(), 3, "parent → child → parent");
    let child_request: Value = serde_json::from_str(&requests[1]).expect("child request JSON");
    assert_eq!(
        child_request["messages"][0]["role"], "system",
        "child system message"
    );
    assert!(
        child_request["messages"][0]["content"]
            .as_str()
            .unwrap()
            .starts_with("You are an independent Reviewer subagent"),
        "{}",
        child_request["messages"][0]["content"]
    );
    assert_eq!(
        child_request["messages"][1]["content"],
        "Review src/lib.rs and report defects."
    );

    let _ = std::fs::remove_dir_all(root);
}

// ---------------------------------------------------------------------------
// 2. /review/start 成功路径
// ---------------------------------------------------------------------------

fn review_reply() -> Vec<Value> {
    let text = "No blocking issues found.\n\n```json\n{\"status\":\"completed\",\"summary\":\"Reviewed the change.\",\"checked\":[\"tracked.txt:1\"],\"findings\":[]}\n```";
    vec![
        json!({"choices": [{"delta": {"role": "assistant", "content": text}}]}),
        json!({
            "choices": [{"delta": {}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 30, "completion_tokens": 10, "total_tokens": 40}
        }),
    ]
}

async fn post_review(app: &meow_server::App) -> (StatusCode, String) {
    let response = app
        .router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/review/start")
                .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .expect("router responds");
    let status = response.status();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("body collects")
        .to_bytes();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn review_start_runs_the_reviewer_subagent_and_returns_ok_output() {
    let _guard = ENV_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let root = temp_root("review");
    let repo = repo_with_changes(&root);
    let sessions = root.join("sessions");
    let session_path = seed_session(&sessions, &repo);
    let parent_id = {
        let store = SessionStore::load(&session_path).expect("load seeded session");
        store.id().expect("parent id")
    };

    let (port, requests) = start_provider(review_reply());
    let providers = json!([{
        "id": "p",
        "name": "Stub",
        "protocol": "openai-chat-completions",
        "baseUrl": format!("http://127.0.0.1:{port}/v1"),
        "apiKey": "contract-key",
        "model": "m",
        "contextWindow": 128000,
        "maxTokens": 4096,
    }]);
    unsafe {
        std::env::set_var("MEOWCODE_PROVIDERS", providers.to_string());
        std::env::set_var("MEOWCODE_PROVIDER_ID", "p");
    }
    meow_server::provider_registry::reseed_from_env();

    let app = app(&root);
    let (status, body) = post_review(&app).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let value: Value = serde_json::from_str(&body).expect("review response JSON");
    assert_eq!(value["ok"], true);
    let output = value["output"].as_str().expect("output string");
    assert!(output.starts_with("Subagent report:"), "{output}");
    assert!(output.contains("No blocking issues found."), "{output}");
    assert!(output.contains("[agent id: "), "{output}");

    // 只有一次模型请求：reviewer 子 Agent（reviewChanges 不经过主模型）。
    let requests = requests.lock().expect("requests mutex").clone();
    assert_eq!(requests.len(), 1, "reviewer only: {requests:?}");
    let request: Value = serde_json::from_str(&requests[0]).expect("reviewer request JSON");
    assert!(
        request["messages"][0]["content"]
            .as_str()
            .unwrap()
            .starts_with("You are an independent Reviewer subagent"),
        "{}",
        request["messages"][0]["content"]
    );
    assert!(
        request["messages"][1]["content"]
            .as_str()
            .unwrap()
            .starts_with("Review the uncommitted changes below."),
        "{}",
        request["messages"][1]["content"]
    );

    // 子会话落盘 + 头部是 reviewer。
    let child_dir = sessions.join("subagents").join(&parent_id);
    // 目录里还有 `.partial/`（Node 收尾只删里面的文件、保留目录），只数会话本身。
    let files: Vec<PathBuf> = std::fs::read_dir(&child_dir)
        .expect("subagent dir")
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| path.extension().is_some_and(|ext| ext == "jsonl"))
        .collect();
    assert_eq!(files.len(), 1, "{files:?}");
    let first = std::fs::read_to_string(&files[0]).expect("child session");
    let header: Value =
        serde_json::from_str(first.lines().next().expect("child header")).expect("header JSON");
    assert_eq!(header["agentKind"], "subagent");
    assert_eq!(header["agentType"], "reviewer");
    assert_eq!(header["parentSessionId"], parent_id.as_str());

    let _ = std::fs::remove_dir_all(root);
}
