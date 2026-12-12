//! `ask_user` 端到端：模型给的选项必须原样进事件，回答要回到工具结果并继续回合。

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use meow_server::config::Config;
use meow_server::events::EventHub;
use meow_server::turn_host::HostSession;
use meow_session::json::JsValue;
use serde_json::{Value, json};
use tower::ServiceExt;

const TOKEN: &str = "ask-user-e2e-token";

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
        unsafe {
            std::env::set_var("MEOWCODE_PROVIDERS", providers.to_string());
            std::env::set_var("MEOWCODE_PROVIDER_ID", "p");
        }
        port
    })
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
            break index + 4;
        }
    };
    let head = String::from_utf8_lossy(&buffer[..head_end]).to_ascii_lowercase();
    let length = head
        .lines()
        .find_map(|line| line.strip_prefix("content-length:"))
        .and_then(|value| value.trim().parse::<usize>().ok())
        .unwrap_or(0);
    while buffer.len() < head_end + length {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(read) => buffer.extend_from_slice(&chunk[..read]),
        }
    }
    let body = String::from_utf8_lossy(&buffer[head_end..]).to_string();
    let answered = body.contains("→ 方案一");

    let response =
        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n";
    let _ = stream.write_all(response.as_bytes());
    let frames = if answered {
        vec![
            json!({"choices": [{"delta": {"role": "assistant", "content": "搞定"}}]}),
            json!({"choices": [{"delta": {}, "finish_reason": "stop"}], "usage": {"prompt_tokens": 10, "completion_tokens": 1}}),
        ]
    } else {
        // 选项按「卡片直觉」用对象形态（label/description），归一化必须能接受
        vec![
            json!({"choices": [{"delta": {"tool_calls": [{
                "index": 0,
                "id": "call_ask_1",
                "type": "function",
                "function": {
                    "name": "ask_user",
                    "arguments": "{\"questions\":[{\"question\":\"选哪个方案？\",\"options\":[{\"label\":\"方案一\",\"description\":\"更稳妥\"},{\"label\":\"方案二\"}]}]}"
                }
            }]}}]}),
            json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}], "usage": {"prompt_tokens": 10, "completion_tokens": 5}}),
        ]
    };
    for frame in frames {
        let _ = stream.write_all(format!("data: {frame}\n\n").as_bytes());
        let _ = stream.flush();
    }
    let _ = stream.write_all(b"data: [DONE]\n\n");
    let _ = stream.flush();
}

fn temp_root() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("meow-ask-e2e-{}", std::process::id()));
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

fn prepare_session(root: &Path) -> PathBuf {
    let sessions = root.join("sessions");
    let workspace = root.join("workspace");
    let path = sessions.join("session.jsonl");
    let mut session = HostSession::create(&path, workspace.to_str().expect("workspace is UTF-8"))
        .expect("create session");
    session
        .store_mut()
        .append_session_settings(&JsValue::parse(r#"{"approvalMode":"full"}"#).unwrap())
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

async fn post(app: &meow_server::App, path: &str, body: &Value) -> StatusCode {
    let request = Request::builder()
        .method("POST")
        .uri(path)
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .expect("build request");
    let response = app.router.clone().oneshot(request).await.expect("router");
    let status = response.status();
    let _ = response.into_body().collect().await;
    status
}

fn entries(path: &Path) -> Vec<Value> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter(|line| !line.trim().is_empty())
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

fn event_of(frame: &str) -> Option<Value> {
    let payload = frame.lines().find_map(|line| line.strip_prefix("data: "))?;
    serde_json::from_str(payload).ok()
}

#[tokio::test]
async fn ask_user_options_reach_the_event_and_answers_continue_the_turn() {
    stub_provider();
    let root = temp_root();
    let session_path = prepare_session(&root);
    let app = app(&root);
    let session_id = entries(&session_path)[0]["id"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let hub: std::sync::Arc<EventHub> = app.state.inner.events.clone();
    let mut subscription = hub.subscribe();

    assert_eq!(
        post(&app, "/session/prompt", &json!({"message": "帮我选个方案"})).await,
        StatusCode::ACCEPTED
    );

    let started = Instant::now();
    let mut ask: Option<Value> = None;
    let mut seen: Vec<String> = Vec::new();
    while started.elapsed() < Duration::from_secs(8) {
        let frame = tokio::time::timeout(Duration::from_secs(8), subscription.receiver.recv())
            .await
            .expect("event timeout")
            .expect("hub still open");
        let Some(event) = event_of(frame.as_ref()) else {
            continue;
        };
        seen.push(event["type"].as_str().unwrap_or("?").to_owned());
        if event["type"] == "ask_user" && event["sessionId"] == session_id.as_str() {
            ask = Some(event);
            break;
        }
    }
    let ask = ask.unwrap_or_else(|| {
        let lines = entries(&session_path);
        panic!("ask_user event never arrived; events={seen:?}; entries={lines:?}");
    });
    let questions = ask["questions"].as_array().expect("questions");
    assert_eq!(questions[0]["question"], "选哪个方案？");
    assert_eq!(questions[0]["options"], json!(["方案一", "方案二"]));
    assert_eq!(questions[0]["descriptions"], json!(["更稳妥", ""]));

    assert_eq!(
        post(
            &app,
            "/session/answer",
            &json!({"callId": ask["callId"], "answers": ["方案一"]}),
        )
        .await,
        StatusCode::OK
    );

    // 回答后回合继续：等 turn_complete，工具结果里带回答
    let started = Instant::now();
    let mut completed = false;
    while started.elapsed() < Duration::from_secs(8) {
        let frame = tokio::time::timeout(Duration::from_secs(8), subscription.receiver.recv())
            .await
            .expect("event timeout")
            .expect("hub still open");
        let Some(event) = event_of(frame.as_ref()) else {
            continue;
        };
        if event["type"] == "turn_complete" && event["sessionId"] == session_id.as_str() {
            assert_eq!(event["status"], "completed");
            completed = true;
            break;
        }
    }
    assert!(completed, "turn did not complete after answering");

    let lines = entries(&session_path);
    let tool_message = lines
        .iter()
        .find(|entry| {
            entry["type"] == "message"
                && entry["message"]["role"] == "tool"
                && entry["message"]["content"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("选哪个方案")
        })
        .expect("tool message with the question");
    assert!(
        tool_message["message"]["content"]
            .as_str()
            .unwrap_or_default()
            .contains("方案一")
    );

    let _ = std::fs::remove_dir_all(&root);
}
