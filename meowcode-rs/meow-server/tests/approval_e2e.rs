//! `run_code` → `meow.write` 的桥接审批 HTTP 端到端（真实路由 + 桩模型）。
//!
//! 走 `POST /session/prompt` 起一条 `ask` 模式的回合，模型（桩 provider 的 SSE）请求一次
//! `run_code`，代码里 `await meow.write("out.txt", "hi")` 触发桥接审批：
//!
//! 1. 回合停在 `approval_required`（`callId` = `<父调用>:host:1`，tool = `write_file`）；
//! 2. `POST /approval/response` 批准 → 文件写出 → `approval_resolved` → 回合继续到
//!    `turn_complete`；
//! 3. 会话文件按 Node 的键序追加 `approval_requested` / `approval` 两条（桥接审批回写）。
//!
//! 拒绝路径同样起一条回合：`approved: false` 后文件不落盘、`approval` 条目的 `approved`
//! 为 `false`，模型第二轮请求能看到拒绝文案，回合照常收尾。
//!
//! 桩 provider 与 `tests/prompt.rs` 同款：最小 TCP 服务回固定 SSE，端口经
//! `MEOWCODE_PROVIDERS` 交给路由。两条用例的桥接 `callId` 用不同的父调用 id
//! （`MEOW_APPROVAL_DENY` 标记选桩）——挂起审批表是进程级单例，并行跑也不会串。

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use meow_server::config::Config;
use meow_server::events::EventHub;
use meow_server::turn_host::HostSession;
use meow_session::json::JsValue;
use serde_json::{Value, json};
use tower::ServiceExt;

const TOKEN: &str = "approval-e2e-token";

// ---------------------------------------------------------------------------
// 桩 provider
// ---------------------------------------------------------------------------

/// 收到的请求体（按序）；断言「模型第二轮看到了工具回执」靠它。
fn requests() -> &'static Mutex<Vec<String>> {
    static REQUESTS: OnceLock<Mutex<Vec<String>>> = OnceLock::new();
    REQUESTS.get_or_init(|| Mutex::new(Vec::new()))
}

fn recorded_requests() -> Vec<String> {
    requests().lock().expect("requests mutex").clone()
}

fn stub_provider() -> u16 {
    static PORT: OnceLock<u16> = OnceLock::new();
    *PORT.get_or_init(|| {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind the stub provider");
        let port = listener.local_addr().expect("stub provider address").port();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                std::thread::spawn(move || serve_provider(stream));
            }
        });
        let providers = json!([{
            "id": "p",
            "name": "Stub",
            "protocol": "openai-chat-completions",
            "baseUrl": format!("http://127.0.0.1:{port}/v1"),
            "apiKey": "approval-key",
            "model": "m",
            "contextWindow": 128000,
            "maxTokens": 4096,
        }]);
        // 进程级环境：路由在请求时读，和 Node 启动时读的是同一组变量。
        unsafe {
            std::env::set_var("MEOWCODE_PROVIDERS", providers.to_string());
            std::env::set_var("MEOWCODE_PROVIDER_ID", "p");
        }
        port
    })
}

fn sse(frames: &[Value]) -> String {
    let mut text = String::new();
    for frame in frames {
        text.push_str("data: ");
        text.push_str(&frame.to_string());
        text.push_str("\n\n");
    }
    text.push_str("data: [DONE]\n\n");
    text
}

/// 模型第一轮：调用一次 `run_code`，代码里经桥接写文件。
/// 父调用 id 按提示词标记选（两条用例并行时挂起表不串）。
fn run_code_round(body: &str) -> String {
    let call_id = if body.contains("MEOW_APPROVAL_DENY") {
        "call_deny"
    } else {
        "call_appr"
    };
    sse(&[
        json!({"choices": [{"delta": {"role": "assistant", "content": "Writing."}}]}),
        json!({"choices": [{"delta": {"tool_calls": [{
            "index": 0,
            "id": call_id,
            "type": "function",
            "function": {"name": "run_code", "arguments": "{\"code\":\"return await meow.write(\\\"out.txt\\\", \\\"hi\\\");\"}"}
        }]}}]}),
        json!({
            "choices": [{"delta": {}, "finish_reason": "tool_calls"}],
            "usage": {"prompt_tokens": 40, "completion_tokens": 8, "total_tokens": 48}
        }),
    ])
}

fn text_round() -> String {
    sse(&[
        json!({"choices": [{"delta": {"role": "assistant", "content": "Done."}}]}),
        json!({
            "choices": [{"delta": {}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 60, "completion_tokens": 2, "total_tokens": 62}
        }),
    ])
}

fn serve_provider(mut stream: TcpStream) {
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
    let body = String::from_utf8_lossy(&buffer).into_owned();
    requests()
        .lock()
        .expect("requests mutex")
        .push(body.clone());
    let reply = if body.contains("tool_call_id") {
        text_round()
    } else {
        run_code_round(&body)
    };
    let response = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncache-control: no-cache\r\nconnection: close\r\n\r\n{reply}"
    );
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
}

// ---------------------------------------------------------------------------
// 临时根 / 会话 / app
// ---------------------------------------------------------------------------

fn temp_root(case: &str) -> PathBuf {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "meow-approval-e2e-{}-{case}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("sessions")).expect("create sessions dir");
    std::fs::create_dir_all(dir.join("workspace")).expect("create workspace dir");
    dir
}

fn app(root: &Path) -> meow_server::App {
    meow_server::build(&Config {
        token: TOKEN.to_owned(),
        port: 0,
        sessions_dir: root.join("sessions"),
        version: "1.6.0".to_owned(),
        workspace: root.join("workspace"),
        home_dir: root.join("home"),
    })
}

/// 造一个 `ask` 模式的「当前会话」：会话文件 + `state.json`（`tests/prompt.rs` 同款）。
fn prepare_session(root: &Path) -> PathBuf {
    let sessions = root.join("sessions");
    let workspace = root.join("workspace");
    let path = sessions.join("session.jsonl");
    let mut session = HostSession::create(&path, workspace.to_str().expect("workspace is UTF-8"))
        .expect("create session");
    let settings =
        JsValue::parse(&json!({ "approvalMode": "ask" }).to_string()).expect("settings json");
    session
        .store_mut()
        .append_session_settings(&settings)
        .expect("append session settings");
    session.close().expect("close session");
    std::fs::write(
        sessions.join("state.json"),
        json!({
            "version": 1,
            "lastSessionFile": path.to_str().expect("session path is UTF-8"),
            "updatedAt": "2026-01-01T00:00:00.000Z",
        })
        .to_string(),
    )
    .expect("write state.json");
    path
}

fn entries(path: &Path) -> Vec<Value> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter(|line| !line.trim().is_empty())
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

// ---------------------------------------------------------------------------
// 路由 / 事件观测
// ---------------------------------------------------------------------------

async fn post(app: &meow_server::App, path: &str, body: &Value) -> (StatusCode, String) {
    let request = Request::builder()
        .method("POST")
        .uri(path)
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .expect("build request");
    let response = app.router.clone().oneshot(request).await.expect("router");
    let status = response.status();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("collect body")
        .to_bytes();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

fn frames(hub: &EventHub) -> Vec<Value> {
    let subscription = hub.subscribe();
    subscription
        .replay
        .iter()
        .filter_map(|frame| {
            let text = frame.frame.as_ref();
            text.lines()
                .find_map(|line| line.strip_prefix("data: "))
                .and_then(|payload| serde_json::from_str::<Value>(payload).ok())
        })
        .collect()
}

async fn wait_for_event(hub: &EventHub, kind: &str, tool: &str) -> Value {
    for _ in 0..600 {
        if let Some(event) = frames(hub)
            .iter()
            .find(|event| event["type"] == kind && event["tool"] == tool)
        {
            return event.clone();
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("no {kind} event for {tool}");
}

async fn wait_for_turn_complete(hub: &EventHub, session_id: &str) -> Value {
    for _ in 0..600 {
        if let Some(event) = frames(hub)
            .iter()
            .rev()
            .find(|event| event["type"] == "turn_complete" && event["sessionId"] == session_id)
        {
            return event.clone();
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("no turn_complete event for {session_id}");
}

/// 把决定投进挂起表。`approval_required` 事件先于登记发出（同一线程的下一行），
/// 路由与回合线程之间可能差一个调度——`handled:false` 就重投一次。
async fn respond_to_approval(app: &meow_server::App, call_id: &str, approved: bool) -> String {
    for _ in 0..600 {
        let (status, body) = post(
            app,
            "/approval/response",
            &json!({"callId": call_id, "approved": approved}),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        if body.contains(r#""handled":true"#) {
            return body;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("approval {call_id} was never registered");
}

fn session_id(path: &Path) -> String {
    entries(path)[0]["id"]
        .as_str()
        .expect("session id")
        .to_owned()
}

fn turn_id(entries: &[Value]) -> String {
    entries
        .iter()
        .find(|entry| entry["type"] == "turn_start")
        .and_then(|entry| entry["turnId"].as_str())
        .expect("turn_start entry")
        .to_owned()
}

// ---------------------------------------------------------------------------
// 批准路径
// ---------------------------------------------------------------------------

#[tokio::test]
async fn an_approved_bridged_write_lands_on_disk_and_in_the_session_log() {
    stub_provider();
    let root = temp_root("approve");
    let session_path = prepare_session(&root);
    let workspace = root.join("workspace");
    let app = app(&root);

    let (status, body) = post(
        &app,
        "/session/prompt",
        &json!({"message": "write via run_code (approve)"}),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(body, r#"{"accepted":true}"#);

    // 回合停在桥接审批：父调用 id 来自桩模型，序号从 1 起。
    let required = wait_for_event(&app.state.inner.events, "approval_required", "write_file").await;
    assert_eq!(required["callId"], "call_appr:host:1");
    assert_eq!(required["sessionId"], session_id(&session_path).as_str());
    assert_eq!(
        required["input"],
        json!({"path": "out.txt", "content": "hi"})
    );
    assert!(required.get("diff").is_some(), "新文件的预览 diff");

    let body = respond_to_approval(&app, "call_appr:host:1", true).await;
    assert_eq!(body, r#"{"success":true,"handled":true}"#);

    let session_id = session_id(&session_path);
    let complete = wait_for_turn_complete(&app.state.inner.events, &session_id).await;
    assert_eq!(complete["status"], "completed");

    // 文件真的写出
    assert_eq!(
        std::fs::read_to_string(workspace.join("out.txt")).expect("approved write"),
        "hi"
    );

    // 事件：approval_required → approval_resolved → 回合收尾
    let events = frames(&app.state.inner.events);
    let position = |kind: &str| {
        events
            .iter()
            .position(|event| event["type"] == kind)
            .unwrap_or_else(|| panic!("no {kind} frame"))
    };
    assert!(position("approval_required") < position("approval_resolved"));
    assert!(position("approval_resolved") < position("turn_complete"));
    let resolved = &events[position("approval_resolved")];
    assert_eq!(resolved["callId"], "call_appr:host:1");
    assert_eq!(resolved["approved"], true);
    assert_eq!(resolved["by"], "user");

    // 会话条目：`approval_requested` + `approval`（键序与 Node 的 append 一致）
    let entries = entries(&session_path);
    let turn = turn_id(&entries);
    let requested = entries
        .iter()
        .find(|entry| entry["type"] == "approval_requested")
        .expect("approval_requested entry");
    let approval = entries
        .iter()
        .find(|entry| entry["type"] == "approval")
        .expect("approval entry");
    assert_eq!(requested["turnId"], turn.as_str());
    assert_eq!(requested["callId"], "call_appr:host:1");
    assert_eq!(requested["tool"], "write_file");
    assert_eq!(
        requested["input"],
        json!({"path": "out.txt", "content": "hi"})
    );
    assert_eq!(approval["turnId"], turn.as_str());
    assert_eq!(approval["callId"], "call_appr:host:1");
    assert_eq!(approval["tool"], "write_file");
    assert_eq!(approval["approved"], true);
    assert!(approval.get("reason").is_none(), "普通 ask 分支不带 reason");

    let _ = std::fs::remove_dir_all(&root);
}

// ---------------------------------------------------------------------------
// 拒绝路径
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_denied_bridged_write_reports_the_refusal_and_skips_the_disk() {
    stub_provider();
    let root = temp_root("deny");
    let session_path = prepare_session(&root);
    let workspace = root.join("workspace");
    let app = app(&root);

    let (status, body) = post(
        &app,
        "/session/prompt",
        &json!({"message": "write via run_code MEOW_APPROVAL_DENY"}),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(body, r#"{"accepted":true}"#);

    let required = wait_for_event(&app.state.inner.events, "approval_required", "write_file").await;
    assert_eq!(required["callId"], "call_deny:host:1");

    let body = respond_to_approval(&app, "call_deny:host:1", false).await;
    assert_eq!(body, r#"{"success":true,"handled":true}"#);

    let session_id = session_id(&session_path);
    let complete = wait_for_turn_complete(&app.state.inner.events, &session_id).await;
    assert_eq!(complete["status"], "completed");

    // 被拒的写不能落盘
    assert!(!workspace.join("out.txt").exists());

    // 事件：拒绝同样发 approval_resolved（approved = false）
    let events = frames(&app.state.inner.events);
    let resolved = events
        .iter()
        .find(|event| event["type"] == "approval_resolved")
        .expect("approval_resolved frame");
    assert_eq!(resolved["callId"], "call_deny:host:1");
    assert_eq!(resolved["approved"], false);

    // 会话条目：`approval` 条目的 approved 为 false
    let entries = entries(&session_path);
    let approval = entries
        .iter()
        .find(|entry| entry["type"] == "approval")
        .expect("approval entry");
    assert_eq!(approval["callId"], "call_deny:host:1");
    assert_eq!(approval["approved"], false);

    // 模型第二轮看到了拒绝文案（拒绝是工具结果，不是回合失败）
    let marker_request = recorded_requests()
        .into_iter()
        .filter(|body| body.contains("MEOW_APPROVAL_DENY"))
        .count();
    assert!(marker_request >= 2, "拒绝后回合必须带着回执再请求一次");
    let second = recorded_requests()
        .into_iter()
        .find(|body| body.contains("MEOW_APPROVAL_DENY") && body.contains("tool_call_id"))
        .expect("second model request");
    assert!(
        second.contains("User denied this tool call"),
        "拒绝文案要回到模型：{second}"
    );

    let _ = std::fs::remove_dir_all(&root);
}
