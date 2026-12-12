//! Anthropic Messages 流式回合：正文增量必须实时到达事件流，metrics 必须带首字与速度。
//!
//! 这是真实用户路径（`protocol: anthropic-messages` 的 DeepSeek 等中转）：曾经只在
//! 流结束后才落整条 assistant 消息，界面「等半天一次性出现」，首字/速度也读不到。

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use meow_server::config::Config;
use meow_server::turn_host::HostSession;
use meow_session::json::JsValue;
use serde_json::{Value, json};
use tower::ServiceExt;

const TOKEN: &str = "prompt-anthropic-token";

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
            "protocol": "anthropic-messages",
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

    let frames = [
        json!({"type":"message_start","message":{"id":"msg_1","role":"assistant","usage":{"input_tokens":10,"output_tokens":1}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hello"}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":" world"}}),
        json!({"type":"content_block_stop","index":0}),
    ];
    let tail = [
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":2}}),
        json!({"type":"message_stop"}),
    ];
    let response =
        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n";
    let _ = stream.write_all(response.as_bytes());
    for frame in frames {
        let _ = stream.write_all(format!("data: {frame}\n\n").as_bytes());
        let _ = stream.flush();
    }
    // decode 窗口必须 >50ms，速度才会结算（与 Node 的最小时间窗一致）
    std::thread::sleep(Duration::from_millis(120));
    for frame in tail {
        let _ = stream.write_all(format!("data: {frame}\n\n").as_bytes());
    }
    let _ = stream.flush();
}

fn temp_root() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("meow-prompt-anthropic-{}", std::process::id()));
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

/// 在事件广播上实时收帧：记录首个 `assistant_delta` 与 `turn_complete` 的到达时刻。
async fn collect_live(
    mut subscription: meow_server::events::Subscription,
    session_id: &str,
) -> (usize, Duration, Duration) {
    let started = std::time::Instant::now();
    let mut deltas = 0usize;
    let mut first_delta: Option<Duration> = None;
    loop {
        let frame = tokio::time::timeout(Duration::from_secs(10), subscription.receiver.recv())
            .await
            .expect("timed out waiting for events")
            .expect("event hub still open");
        let text = frame.as_ref();
        let Some(payload) = text.lines().find_map(|line| line.strip_prefix("data: ")) else {
            continue;
        };
        let Ok(event) = serde_json::from_str::<Value>(payload) else {
            continue;
        };
        if event["type"] == "assistant_delta" {
            deltas += 1;
            if first_delta.is_none() {
                first_delta = Some(started.elapsed());
            }
        }
        if event["type"] == "turn_complete" && event["sessionId"] == session_id {
            return (
                deltas,
                first_delta.expect("a delta before completion"),
                started.elapsed(),
            );
        }
    }
}

#[tokio::test]
async fn anthropic_stream_emits_deltas_and_metrics() {
    stub_provider();
    let root = temp_root();
    let session_path = prepare_session(&root);
    let app = app(&root);
    let session_id = {
        let entries = entries(&session_path);
        entries[0]["id"].as_str().unwrap_or_default().to_owned()
    };
    // 先订阅再发请求：要证明增量是「流中实时到达」而不是回合结束后一次性补齐
    let subscription = app.state.inner.events.subscribe();
    let live_session = session_id.clone();
    let live = tokio::spawn(async move { collect_live(subscription, &live_session).await });

    assert_eq!(
        post(&app, "/session/prompt", &json!({"message": "hi"})).await,
        StatusCode::ACCEPTED
    );
    let (deltas, first_delta_at, completed_at) = live.await.expect("live collector");
    // 正文至少分两段到达；且首个增量要比回合结束早出 60ms 以上（桩在尾部停了 120ms）
    assert!(
        deltas >= 2,
        "expected streamed assistant deltas, got {deltas}"
    );
    assert!(
        first_delta_at + Duration::from_millis(60) <= completed_at,
        "deltas were not streamed live: first={first_delta_at:?} complete={completed_at:?}"
    );

    let lines = entries(&session_path);
    let metrics = lines
        .iter()
        .find(|entry| entry["type"] == "metrics")
        .expect("metrics entry");
    assert!(
        metrics["firstTokenMs"].as_f64().is_some(),
        "metrics: {metrics}"
    );
    assert!(
        metrics["tokensPerSecond"].as_f64().is_some(),
        "metrics: {metrics}"
    );
    let assistant = lines
        .iter()
        .find(|entry| entry["type"] == "message" && entry["message"]["role"] == "assistant")
        .expect("assistant message");
    assert_eq!(assistant["message"]["content"], "Hello world");

    let _ = std::fs::remove_dir_all(&root);
}
