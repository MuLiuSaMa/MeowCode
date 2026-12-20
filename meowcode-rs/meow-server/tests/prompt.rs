//! `POST /session/prompt`：Node 录制的契约（`fixtures/prompt-route/cases.json`）+ 并发 / 工具链路。
//!
//! 比什么：
//! - **响应**：状态码、`content-type` / `cache-control`、响应体原文（键序即契约）；
//! - **回合真的起来了**：`turn_start` 的 `text` / `providerId` / `model` / `approvalMode`、
//!   `turn_end` 的 `status`（Node 录制里 `expect.turn` 的那几项）；
//! - **同会话并发**：两次 202，两个回合按到达顺序串行，各自 `turn_end` 完成；
//! - **工具链路**：模型请求里的工具目录能真正跑 `read_file`，工具回执回到第二轮请求。
//!
//! 桩 provider：一个最小 HTTP 服务，回固定 SSE；请求体里带 `tool_call_id`（第二轮）就收尾，
//! 带 `USE_READ_FILE` 就先要一次 `read_file`；带 `long task` 就挂起不出数据（会话忙用例）。
//! 端口由 `MEOWCODE_PROVIDERS` 交给路由（与桌面端 `buildServerEnv` 同一条来源）。

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode, header};
use http_body_util::BodyExt;
use meow_server::config::Config;
use meow_server::events::EventHub;
use meow_server::turn_host::HostSession;
use meow_session::json::JsValue;
use serde_json::{Value, json};
use tower::ServiceExt;

const TOKEN: &str = "prompt-route-contract-token";

// ---------------------------------------------------------------------------
// fixture
// ---------------------------------------------------------------------------

fn fixture() -> Value {
    serde_json::from_str(include_str!("../../fixtures/prompt-route/cases.json"))
        .expect("fixtures/prompt-route/cases.json is valid JSON")
}

// ---------------------------------------------------------------------------
// 桩 provider
// ---------------------------------------------------------------------------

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
            "apiKey": "contract-key",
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

fn text_round() -> String {
    sse(&[
        json!({"choices": [{"delta": {"role": "assistant", "content": "Hi"}}]}),
        json!({
            "choices": [{"delta": {}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 12, "completion_tokens": 1, "total_tokens": 13}
        }),
    ])
}

fn read_file_round() -> String {
    sse(&[
        json!({"choices": [{"delta": {"role": "assistant", "content": "Reading."}}]}),
        json!({"choices": [{"delta": {"tool_calls": [{
            "index": 0,
            "id": "call_1",
            "type": "function",
            "function": {"name": "read_file", "arguments": "{\"path\":\"a.txt\"}"}
        }]}}]}),
        json!({
            "choices": [{"delta": {}, "finish_reason": "tool_calls"}],
            "usage": {"prompt_tokens": 40, "completion_tokens": 8, "total_tokens": 48}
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
    if body.contains("long task") {
        // 挂起：只写响应头和一行注释，回合会一直处于运行中（会话忙用例）。
        let head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncache-control: no-cache\r\nconnection: keep-alive\r\n\r\n: waiting\n\n";
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.flush();
        std::thread::sleep(Duration::from_secs(300));
        return;
    }
    let body = if body.contains("tool_call_id") {
        text_round()
    } else if body.contains("USE_READ_FILE") {
        read_file_round()
    } else {
        text_round()
    };
    let response = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncache-control: no-cache\r\nconnection: close\r\n\r\n{body}"
    );
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
}

// ---------------------------------------------------------------------------
// 临时根 / 会话 / app
// ---------------------------------------------------------------------------

fn temp_root(case: &str) -> PathBuf {
    let safe: String = case
        .chars()
        .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '-' })
        .collect();
    let dir = std::env::temp_dir().join(format!("meow-prompt-route-{}-{safe}", std::process::id()));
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
        version: "1.7.0".to_owned(),
        workspace: root.join("workspace"),
        home_dir: root.join("home"),
    })
}

/// 造一个「当前会话」：会话文件 + `state.json`（Node 的 `/session/new` + 激活写盘）。
fn prepare_session(root: &Path, approval_mode: Option<&str>) -> PathBuf {
    let sessions = root.join("sessions");
    let workspace = root.join("workspace");
    let path = sessions.join("session.jsonl");
    let mut session = HostSession::create(&path, workspace.to_str().expect("workspace is UTF-8"))
        .expect("create session");
    if let Some(mode) = approval_mode {
        let settings =
            JsValue::parse(&json!({ "approvalMode": mode }).to_string()).expect("settings json");
        session
            .store_mut()
            .append_session_settings(&settings)
            .expect("append session settings");
    }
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

fn expand_body(body: &Value) -> Value {
    if let Some(repeat) = body.get("messageRepeat").and_then(Value::as_array) {
        let repeat_char = repeat[0].as_str().expect("repeat char");
        let count = repeat[1].as_u64().expect("repeat count") as usize;
        return json!({ "message": repeat_char.repeat(count) });
    }
    body.clone()
}

async fn post(app: &meow_server::App, path: &str, body: &Value) -> (StatusCode, HeaderMap, String) {
    let request = Request::builder()
        .method("POST")
        .uri(path)
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .expect("build request");
    let response = app.router.clone().oneshot(request).await.expect("router");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("collect body")
        .to_bytes();
    (
        status,
        headers,
        String::from_utf8_lossy(&bytes).into_owned(),
    )
}

// ---------------------------------------------------------------------------
// 会话文件观测
// ---------------------------------------------------------------------------

fn entries(path: &Path) -> Vec<Value> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter(|line| !line.trim().is_empty())
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

fn pick(entry: &Value, keys: &[&str]) -> Value {
    let mut out = serde_json::Map::new();
    for key in keys {
        if let Some(value) = entry.get(*key) {
            out.insert((*key).to_owned(), value.clone());
        }
    }
    Value::Object(out)
}

fn observe_turn(entries: &[Value]) -> Value {
    let mut turn_starts = Vec::new();
    let mut turn_ends = Vec::new();
    for entry in entries {
        match entry["type"].as_str() {
            Some("turn_start") => turn_starts.push(pick(
                entry,
                &["text", "queueId", "providerId", "model", "approvalMode"],
            )),
            Some("turn_end") => turn_ends.push(pick(entry, &["status"])),
            _ => {}
        }
    }
    json!({ "turnStarts": turn_starts, "turnEnds": turn_ends })
}

/// 等 EventHub 里出现 `turn_complete`（回合在会话线程里跑，HTTP 早就回了 202）。
async fn wait_for_turn_complete(hub: &EventHub, session_id: &str) -> Value {
    for _ in 0..600 {
        let subscription = hub.subscribe();
        for frame in subscription.replay.iter().rev() {
            let text = frame.frame.as_ref();
            let Some(payload) = text.lines().find_map(|line| line.strip_prefix("data: ")) else {
                continue;
            };
            let Ok(event) = serde_json::from_str::<Value>(payload) else {
                continue;
            };
            if event["type"] == "turn_complete" && event["sessionId"] == session_id {
                return event;
            }
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("no turn_complete event for {session_id}");
}

async fn wait_for_entries(path: &Path, kind: &str, count: usize) -> Vec<Value> {
    for _ in 0..600 {
        let current = entries(path);
        if current.iter().filter(|entry| entry["type"] == kind).count() >= count {
            return current;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("no {count} {kind} entries in {}", path.display());
}

// ---------------------------------------------------------------------------
// 契约：逐字节响应 + 回合落盘
// ---------------------------------------------------------------------------

#[tokio::test]
async fn recorded_prompt_cases_match_node_byte_for_byte() {
    stub_provider();
    let fixture = fixture();
    for case in fixture["cases"].as_array().expect("cases array") {
        let name = case["name"].as_str().expect("case name");
        let root = temp_root(name);
        let session_path = if case["session"]["create"] == true {
            Some(prepare_session(
                &root,
                case["session"]["approvalMode"].as_str(),
            ))
        } else {
            None
        };
        let app = app(&root);
        let body = expand_body(&case["body"]);
        let (status, headers, text) = post(&app, "/session/prompt", &body).await;
        let expect = &case["expect"];
        assert_eq!(
            u16::from(status),
            expect["status"].as_u64().expect("status") as u16,
            "{name}: status"
        );
        assert_eq!(
            headers[header::CONTENT_TYPE],
            expect["contentType"].as_str().expect("contentType"),
            "{name}: content-type"
        );
        assert_eq!(
            headers[header::CACHE_CONTROL],
            expect["cacheControl"].as_str().expect("cacheControl"),
            "{name}: cache-control"
        );
        assert_eq!(
            text,
            expect["bodyText"].as_str().expect("bodyText"),
            "{name}: body"
        );

        if case["observeBusy"] == true {
            // 先确认第一条真的在跑，第二条才是「会话忙」（Node 录制的口径）。
            let session_path = session_path.as_ref().expect("busy cases create a session");
            wait_for_entries(session_path, "turn_start", 1).await;
        }
        if let Some(second) = case.get("then") {
            let (status, headers, text) =
                post(&app, "/session/prompt", &expand_body(&second["body"])).await;
            let want = &expect["second"];
            assert_eq!(
                u16::from(status),
                want["status"].as_u64().expect("second status") as u16,
                "{name}: second status"
            );
            assert_eq!(
                headers[header::CONTENT_TYPE],
                want["contentType"].as_str().expect("second contentType"),
                "{name}: second content-type"
            );
            assert_eq!(
                headers[header::CACHE_CONTROL],
                want["cacheControl"].as_str().expect("second cacheControl"),
                "{name}: second cache-control"
            );
            assert_eq!(
                text,
                want["bodyText"].as_str().expect("second bodyText"),
                "{name}: second body"
            );
        }

        if let Some(expected_turn) = case.get("expect").and_then(|expect| expect.get("turn")) {
            let session_path = session_path.expect("turn cases create a session");
            let session_id = session_id_of(&session_path);
            let complete = wait_for_turn_complete(&app.state.inner.events, &session_id).await;
            assert_eq!(complete["status"], "completed", "{name}: turn status");
            let observed = observe_turn(&entries(&session_path));
            let expected = json!({
                "turnStarts": &expected_turn["turnStarts"],
                "turnEnds": &expected_turn["turnEnds"],
            });
            assert_eq!(observed, expected, "{name}: session turn entries");
        }

        let _ = std::fs::remove_dir_all(&root);
    }
}

fn session_id_of(path: &Path) -> String {
    entries(path)[0]["id"]
        .as_str()
        .expect("session id")
        .to_owned()
}

// ---------------------------------------------------------------------------
// 同会话并发：排队，不是拒绝
// ---------------------------------------------------------------------------

#[tokio::test]
async fn same_session_prompts_queue_and_run_in_order() {
    stub_provider();
    let root = temp_root("queue");
    let session_path = prepare_session(&root, None);
    let app = app(&root);

    let (first_status, _, first_body) =
        post(&app, "/session/prompt", &json!({"message": "first"})).await;
    let (second_status, _, second_body) = post(
        &app,
        "/session/prompt",
        &json!({"message": "second", "queueId": "q-2"}),
    )
    .await;
    assert_eq!(first_status, StatusCode::ACCEPTED);
    assert_eq!(second_status, StatusCode::ACCEPTED);
    assert_eq!(first_body, "{\"accepted\":true}");
    assert_eq!(second_body, "{\"accepted\":true}");

    let entries = wait_for_entries(&session_path, "turn_end", 2).await;
    // 排队回合的 `turn_start` 带 `queueId`、不带 `text`（`runtime.ts:3792` 的二选一展开）。
    let starts: Vec<&serde_json::Value> = entries
        .iter()
        .filter(|entry| entry["type"] == "turn_start")
        .collect();
    assert_eq!(starts.len(), 2);
    assert_eq!(starts[0]["text"], "first");
    assert!(starts[0].get("queueId").is_none());
    assert!(starts[1].get("text").is_none());
    assert_eq!(starts[1]["queueId"], "q-2");
    let ends = entries
        .iter()
        .filter(|entry| entry["type"] == "turn_end")
        .count();
    assert_eq!(ends, 2);
    let _ = std::fs::remove_dir_all(&root);
}

// ---------------------------------------------------------------------------
// 工具链路：HTTP 起回合 → read_file 真的执行 → 回执进第二轮请求
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_prompted_turn_runs_read_tools_over_http() {
    stub_provider();
    let root = temp_root("read-tool");
    std::fs::write(root.join("workspace").join("a.txt"), "hello\n").expect("write workspace file");
    let session_path = prepare_session(&root, None);
    let app = app(&root);
    let session_id = session_id_of(&session_path);

    let (status, _, _) = post(
        &app,
        "/session/prompt",
        &json!({"message": "USE_READ_FILE please"}),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);

    let complete = wait_for_turn_complete(&app.state.inner.events, &session_id).await;
    assert_eq!(complete["status"], "completed");

    let lines = entries(&session_path);
    let tool_message = lines
        .iter()
        .find(|entry| entry["type"] == "message" && entry["message"]["role"] == "tool")
        .expect("a tool message is persisted");
    assert_eq!(tool_message["message"]["name"], "read_file");
    assert_eq!(tool_message["message"]["content"], "1: hello\n2: ");
    let assistant = lines
        .iter()
        .filter(|entry| entry["type"] == "message")
        .filter_map(|entry| entry["message"]["tool_calls"].as_array())
        .flatten()
        .next()
        .expect("the assistant message carries the tool call");
    assert_eq!(assistant["function"]["name"], "read_file");
    let _ = std::fs::remove_dir_all(&root);
}

// ---------------------------------------------------------------------------
// 自动标题：首条用户消息结束后后台生成，落盘并广播 session_title
// ---------------------------------------------------------------------------

#[tokio::test]
async fn first_prompt_generates_and_broadcasts_a_session_title() {
    stub_provider();
    let root = temp_root("auto-title");
    let session_path = prepare_session(&root, None);
    let app = app(&root);
    let session_id = session_id_of(&session_path);

    let (status, _, _) = post(
        &app,
        "/session/prompt",
        &json!({"message": "fix the login bug"}),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    wait_for_turn_complete(&app.state.inner.events, &session_id).await;

    let mut landed = None;
    for _ in 0..600 {
        let title_entry = entries(&session_path)
            .into_iter()
            .find(|entry| entry["type"] == "title");
        let saw_event = app
            .state
            .inner
            .events
            .subscribe()
            .replay
            .iter()
            .any(|frame| {
                let text = frame.frame.as_ref();
                text.contains("\"type\":\"session_title\"") && text.contains(&session_id)
            });
        if let (Some(entry), true) = (title_entry, saw_event) {
            landed = Some(entry);
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let title_entry = landed.expect("auto title entry and session_title event");
    assert_eq!(title_entry["title"], "Hi", "stub provider answers 'Hi'");
    let title_usage = entries(&session_path)
        .into_iter()
        .find(|entry| entry["type"] == "usage" && entry["source"] == "title")
        .expect("title usage is recorded");
    assert_eq!(title_usage["providerId"], "p");
    assert_eq!(title_usage["model"], "m");
    let _ = std::fs::remove_dir_all(&root);
}
