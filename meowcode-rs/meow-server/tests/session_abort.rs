//! `POST /session/abort` 必须**打断正在进行的流**，并以 aborted 收尾
//! （Node：`status = "aborted"`、不发 error 事件、半截 assistant 落盘）。

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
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

const TOKEN: &str = "session-abort-token";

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

    let response =
        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n";
    let _ = stream.write_all(response.as_bytes());
    // 先吐一段正文，再长时间挂住：中止必须在这里把流掐断
    let first = json!({"choices": [{"delta": {"role": "assistant", "content": "hello"}}]});
    let _ = stream.write_all(format!("data: {first}\n\n").as_bytes());
    let _ = stream.flush();
    std::thread::sleep(Duration::from_secs(8));
    let tail = json!({"choices": [{"delta": {}, "finish_reason": "stop"}], "usage": {"prompt_tokens": 3, "completion_tokens": 1}});
    let _ = stream.write_all(format!("data: {tail}\n\ndata: [DONE]\n\n").as_bytes());
    let _ = stream.flush();
}

fn temp_root() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("meow-session-abort-{}", std::process::id()));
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
async fn abort_interrupts_the_inflight_stream_and_settles_as_aborted() {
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
        post(&app, "/session/prompt", &json!({"message": "hi"})).await,
        StatusCode::ACCEPTED
    );

    let started = std::time::Instant::now();
    let mut saw_delta = false;
    let mut saw_error_event = false;
    let mut turn_status: Option<String> = None;
    while started.elapsed() < Duration::from_secs(6) {
        let frame = tokio::time::timeout(Duration::from_secs(6), subscription.receiver.recv())
            .await
            .expect("event timeout")
            .expect("hub still open");
        let Some(event) = event_of(frame.as_ref()) else {
            continue;
        };
        match event["type"].as_str() {
            Some("assistant_delta") => {
                if !saw_delta {
                    saw_delta = true;
                    // 流已经开始：此刻按「停止」
                    assert_eq!(
                        post(&app, "/session/abort", &json!({})).await,
                        StatusCode::OK
                    );
                }
            }
            Some("error") => saw_error_event = true,
            Some("turn_complete") if event["sessionId"] == session_id.as_str() => {
                turn_status = event["status"].as_str().map(str::to_owned);
                break;
            }
            _ => {}
        }
    }
    assert!(saw_delta, "the stub never streamed a delta");
    assert_eq!(turn_status.as_deref(), Some("aborted"));
    assert!(!saw_error_event, "abort must not emit an error event");
    // 中止必须真的掐断流：远小于桩尾部挂住的 8s
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "abort did not interrupt the in-flight stream ({:?})",
        started.elapsed()
    );

    let lines = entries(&session_path);
    let end = lines
        .iter()
        .rev()
        .find(|entry| entry["type"] == "turn_end")
        .expect("turn_end");
    assert_eq!(end["status"], "aborted");
    assert!(
        end.get("error").is_none(),
        "aborted turn_end must not carry an error"
    );
    let assistant = lines
        .iter()
        .find(|entry| entry["type"] == "message" && entry["message"]["role"] == "assistant")
        .expect("partial assistant should be finalized");
    assert!(
        assistant["message"]["content"]
            .as_str()
            .unwrap_or_default()
            .contains("hello")
    );

    let _ = std::fs::remove_dir_all(&root);
}
