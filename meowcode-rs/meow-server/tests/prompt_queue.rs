//! `queued_prompt` 落盘与交付：会话忙时入队的 prompt 进会话文件，轮到时带 `queueId` 起回合。
//!
//! 走完整的 HTTP 路径（`POST /session/prompt` → 会话线程 → `queue/*`），钉住：
//!
//! 1. **回合运行中入队**：有回合在跑时，新 prompt 登记成排队项，`queued_prompt` 条目在回合
//!    结束**之前**就进了会话文件（会话线程在流式输出的 partial 检查点前排空代写槽）；
//! 2. **排队项可编辑**：`queue/reorder` 调顺序、`queue/remove` 移除并落 `queued_prompt_removed`、
//!    `queue/edit` 原位改正文并再落一条同 id 的 `queued_prompt`；响应体与 Node 同形；
//! 3. **按队列交付**：被移除的排队项不再执行；留下的那条在当前回合结束后起回合，
//!    `turn_start` 落的是 `queueId` 而不是 `text`；
//! 4. **重启可恢复**：跑完后每条 `queued_prompt` 都已被移除或交付（`recoveredQueue` 为空）。
//!
//! 已知边界（见 `routes_prompt` 模块文档）：代写条目在会话线程下一次写会话文件 / partial 时
//! 落盘；模型完全静默或长命令执行期间要等到那之后。这里用「缓慢流式输出」的桩让写入点
//! 持续出现。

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

const TOKEN: &str = "prompt-queue-token";
/// 让首个回合持续输出这么久（帧数 × 间隔），期间完成入队 / 排序 / 移除 / 编辑。
const SLOW_FRAMES: usize = 40;
const SLOW_FRAME_INTERVAL: Duration = Duration::from_millis(150);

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

fn read_request(stream: &mut TcpStream) -> Option<String> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 8192];
    let head_end = loop {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => return None,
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
    Some(String::from_utf8_lossy(&buffer).into_owned())
}

fn respond(mut stream: TcpStream, payload: String) {
    let response = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncache-control: no-cache\r\nconnection: close\r\n\r\n{payload}"
    );
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
}

fn serve_provider(mut stream: TcpStream) {
    let Some(body) = read_request(&mut stream) else {
        return;
    };
    if !body.contains("\"content\":\"slow turn\"") {
        respond(
            stream,
            "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":\"Done.\"}}]}\n\n\
             data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":12,\"completion_tokens\":1,\"total_tokens\":13}}\n\n\
             data: [DONE]\n\n"
                .to_owned(),
        );
        return;
    }
    // 缓慢流式输出：每帧一个字符，持续 SLOW_FRAMES × 间隔
    let _ = stream.write_all(
        b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncache-control: no-cache\r\nconnection: close\r\n\r\n",
    );
    let _ = stream.flush();
    for _ in 0..SLOW_FRAMES {
        std::thread::sleep(SLOW_FRAME_INTERVAL);
        if stream
            .write_all(b"data: {\"choices\":[{\"delta\":{\"content\":\".\"}}]}\n\n")
            .is_err()
        {
            return;
        }
        let _ = stream.flush();
    }
    let _ = stream.write_all(
        b"data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":12,\"completion_tokens\":2,\"total_tokens\":14}}\n\ndata: [DONE]\n\n",
    );
    let _ = stream.flush();
}

fn temp_root(case: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("meow-prompt-queue-{}-{case}", std::process::id()));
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

/// 造一个「当前会话」：auto 审批、default 模式（不触发治理门禁）。
fn prepare_session(root: &Path) -> PathBuf {
    let sessions = root.join("sessions");
    let workspace = root.join("workspace");
    let path = sessions.join("session.jsonl");
    let mut session = HostSession::create(&path, workspace.to_str().expect("workspace is UTF-8"))
        .expect("create session");
    let settings =
        JsValue::parse(&json!({ "approvalMode": "auto", "mode": "default" }).to_string())
            .expect("settings json");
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

async fn get(app: &meow_server::App, path: &str) -> (StatusCode, Value) {
    let request = Request::builder()
        .method("GET")
        .uri(path)
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .body(Body::empty())
        .expect("build request");
    let response = app.router.clone().oneshot(request).await.expect("router");
    let status = response.status();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("collect body")
        .to_bytes();
    let text = String::from_utf8_lossy(&bytes);
    (
        status,
        serde_json::from_str(&text).unwrap_or_else(|_| json!(text.as_ref())),
    )
}

async fn post(app: &meow_server::App, path: &str, body: &Value) -> (StatusCode, Value) {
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
    let text = String::from_utf8_lossy(&bytes);
    (
        status,
        serde_json::from_str(&text).unwrap_or_else(|_| json!(text.as_ref())),
    )
}

fn entries(path: &Path) -> Vec<Value> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter(|line| !line.trim().is_empty())
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

fn session_id_of(path: &Path) -> String {
    entries(path).first().expect("session header")["id"]
        .as_str()
        .expect("header id")
        .to_owned()
}

async fn wait_for_entries(path: &Path, kind: &str, count: usize) -> Vec<Value> {
    for _ in 0..1200 {
        let current = entries(path);
        if current.iter().filter(|entry| entry["type"] == kind).count() >= count {
            return current;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("no {count} {kind} entries in {}", path.display());
}

async fn wait_for_turn_completes(hub: &EventHub, session_id: &str, count: usize) {
    for _ in 0..1200 {
        let done = hub
            .subscribe()
            .replay
            .iter()
            .filter_map(|frame| {
                frame
                    .frame
                    .as_ref()
                    .lines()
                    .find_map(|line| line.strip_prefix("data: "))
            })
            .filter_map(|payload| serde_json::from_str::<Value>(payload).ok())
            .filter(|event| event["type"] == "turn_complete" && event["sessionId"] == session_id)
            .count();
        if done >= count {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("fewer than {count} turn_complete events for {session_id}");
}

#[tokio::test]
async fn prompts_queued_behind_a_running_turn_are_persisted_and_delivered() {
    stub_provider();
    let root = temp_root("queue");
    let session_path = prepare_session(&root);
    let app = app(&root);
    let hub = &app.state.inner.events;

    // ── 回合 A：缓慢流式输出 ──
    let (status, body) = post(&app, "/session/prompt", &json!({ "message": "slow turn" })).await;
    assert_eq!(u16::from(status), 202, "prompt A: {body}");
    let session_id = session_id_of(&session_path);
    wait_for_entries(&session_path, "turn_start", 1).await;

    // ── A 运行中：B（自带 queueId）与 C（自动生成）入队 ──
    let (status, body) = post(
        &app,
        "/session/prompt",
        &json!({ "message": "follow-up", "queueId": "q-follow" }),
    )
    .await;
    assert_eq!(u16::from(status), 202, "prompt B: {body}");
    let (status, body) = post(&app, "/session/prompt", &json!({ "message": "another" })).await;
    assert_eq!(u16::from(status), 202, "prompt C: {body}");

    // 排队条目在 A 结束之前就落了盘
    let queued = wait_for_entries(&session_path, "queued_prompt", 2).await;
    let persisted: Vec<(String, String)> = queued
        .iter()
        .filter(|entry| entry["type"] == "queued_prompt")
        .map(|entry| {
            (
                entry["queueId"].as_str().unwrap_or_default().to_owned(),
                entry["text"].as_str().unwrap_or_default().to_owned(),
            )
        })
        .collect();
    assert!(
        persisted.contains(&("q-follow".to_owned(), "follow-up".to_owned())),
        "B's queued_prompt is on disk: {persisted:?}"
    );
    let other_id = persisted
        .iter()
        .find(|(id, _)| id != "q-follow")
        .map(|(id, _)| id.clone())
        .expect("C's queued_prompt has a generated id");
    assert!(
        hub.subscribe()
            .replay
            .iter()
            .all(|frame| !frame.frame.as_ref().contains("\"turn_complete\"")),
        "turn A is still running"
    );

    // ── 排队项可编辑：排序 → 移除 C → 编辑 B ──
    let (status, body) = post(
        &app,
        "/session/queue/reorder",
        &json!({ "id": "q-follow", "beforeId": null }),
    )
    .await;
    assert_eq!(u16::from(status), 200, "reorder: {body}");
    assert_eq!(
        body,
        json!({
            "reordered": true,
            "queuedPrompts": [
                { "id": other_id, "text": "another" },
                { "id": "q-follow", "text": "follow-up" },
            ]
        }),
        "reorder response mirrors Node's `{{ reordered, queuedPrompts }}`"
    );

    let (status, body) = post(&app, "/session/queue/remove", &json!({ "id": other_id })).await;
    assert_eq!(u16::from(status), 200, "remove: {body}");
    assert_eq!(body, json!({ "removed": true }));
    // 已经不在队列里：404 not_queued
    let (status, body) = post(&app, "/session/queue/remove", &json!({ "id": other_id })).await;
    assert_eq!(u16::from(status), 404, "remove twice: {body}");
    assert_eq!(body["error"]["code"], "not_queued");

    let (status, body) = post(
        &app,
        "/session/queue/edit",
        &json!({ "id": "q-follow", "message": "follow-up (edited)" }),
    )
    .await;
    assert_eq!(u16::from(status), 200, "edit: {body}");
    assert_eq!(
        body,
        json!({
            "edited": true,
            "queuedPrompts": [{ "id": "q-follow", "text": "follow-up (edited)" }],
        })
    );

    // 仍在内存队列里的项不能再出现在 `recoveredPrompts`（「上次退出时还没发送」）：
    // 落盘的 queued_prompt 只是登记，不代表上次进程退出。
    let (status, snapshot) = get(&app, "/session").await;
    assert_eq!(u16::from(status), 200, "snapshot: {snapshot}");
    assert_eq!(
        snapshot["queuedPrompts"],
        json!([{ "id": "q-follow", "text": "follow-up (edited)" }])
    );
    assert_eq!(snapshot["recoveredPrompts"], json!([]));

    // ── A 结束：被移除的 C 不再执行，B 起回合 ──
    wait_for_turn_completes(hub, &session_id, 2).await;
    // 排队项真正开跑时的 message_start 必须带 queuedId（+ 改写后的正文）：
    // 前端靠它把排队 chip 移出队列并把用户气泡补进时间线。
    let queue_start = hub
        .subscribe()
        .replay
        .iter()
        .filter_map(|frame| {
            frame
                .frame
                .as_ref()
                .lines()
                .find_map(|line| line.strip_prefix("data: "))
        })
        .filter_map(|payload| serde_json::from_str::<Value>(payload).ok())
        .find(|event| event["type"] == "message_start" && event["queuedId"] == "q-follow")
        .expect("queued turn's message_start carries queuedId");
    assert_eq!(queue_start["text"], "follow-up (edited)");
    let all = wait_for_entries(&session_path, "turn_end", 2).await;

    let starts: Vec<&Value> = all
        .iter()
        .filter(|entry| entry["type"] == "turn_start")
        .collect();
    assert_eq!(
        starts.len(),
        2,
        "only A and B started; the removed C did not"
    );
    assert_eq!(starts[0]["text"], "slow turn", "A was a direct prompt");
    assert!(
        starts[0].get("queueId").is_none(),
        "a direct prompt's turn_start has no queueId"
    );
    // 排队交付的回合：`queueId` 与 `text` 二选一
    assert_eq!(
        starts[1]["queueId"], "q-follow",
        "B was delivered as a queued prompt"
    );
    assert!(starts[1].get("text").is_none(), "queueId replaces text");

    let user_texts: Vec<String> = all
        .iter()
        .filter(|entry| entry["type"] == "message" && entry["message"]["role"] == "user")
        .map(|entry| {
            entry["message"]["content"]
                .as_str()
                .unwrap_or_default()
                .to_owned()
        })
        .collect();
    assert_eq!(
        user_texts,
        ["slow turn", "follow-up (edited)"],
        "B ran with the edited text, C never ran"
    );

    // ── 会话文件：排队条目的完整轨迹 ──
    let queued_b: Vec<&Value> = all
        .iter()
        .filter(|entry| entry["type"] == "queued_prompt" && entry["queueId"] == "q-follow")
        .collect();
    assert_eq!(
        queued_b.len(),
        2,
        "edit appends a second queued_prompt with the same id"
    );
    assert_eq!(queued_b[0]["text"], "follow-up");
    assert_eq!(queued_b[1]["text"], "follow-up (edited)");
    let removed: Vec<&Value> = all
        .iter()
        .filter(|entry| entry["type"] == "queued_prompt_removed")
        .collect();
    assert_eq!(removed.len(), 1, "only C was removed");
    assert_eq!(removed[0]["queueId"], other_id);
    assert_eq!(removed[0]["reason"], "user");

    // 重启恢复口径（`recoveredQueue`）：每条排队项都已被移除或交付，没有悬空的
    let removed_ids: Vec<&str> = removed
        .iter()
        .map(|entry| entry["queueId"].as_str().unwrap())
        .collect();
    let delivered_ids: Vec<&str> = starts
        .iter()
        .filter_map(|entry| entry["queueId"].as_str())
        .collect();
    for entry in all.iter().filter(|entry| entry["type"] == "queued_prompt") {
        let id = entry["queueId"].as_str().unwrap();
        assert!(
            removed_ids.contains(&id) || delivered_ids.contains(&id),
            "queued prompt {id} is neither removed nor delivered"
        );
    }
}

#[tokio::test]
async fn interrupt_prompt_aborts_the_running_turn_and_jumps_the_queue() {
    stub_provider();
    let root = temp_root("interrupt");
    let session_path = prepare_session(&root);
    let app = app(&root);
    let hub = &app.state.inner.events;
    let session_id = session_id_of(&session_path);

    let (status, body) = post(&app, "/session/prompt", &json!({ "message": "slow turn" })).await;
    assert_eq!(u16::from(status), 202, "prompt A: {body}");
    wait_for_entries(&session_path, "turn_start", 1).await;

    let (status, body) = post(
        &app,
        "/session/prompt",
        &json!({ "message": "normal follow-up", "queueId": "q-normal" }),
    )
    .await;
    assert_eq!(u16::from(status), 202, "normal queued prompt: {body}");

    let (status, body) = post(
        &app,
        "/session/prompt",
        &json!({ "message": "jump now", "queueId": "q-jump", "interrupt": true }),
    )
    .await;
    assert_eq!(u16::from(status), 202, "interrupting prompt: {body}");

    wait_for_turn_completes(hub, &session_id, 3).await;
    let all = wait_for_entries(&session_path, "turn_end", 3).await;
    let starts: Vec<&Value> = all
        .iter()
        .filter(|entry| entry["type"] == "turn_start")
        .collect();
    let ids: Vec<&str> = starts
        .iter()
        .map(|entry| {
            entry["queueId"]
                .as_str()
                .or_else(|| entry["text"].as_str())
                .unwrap_or_default()
        })
        .collect();
    assert_eq!(
        ids,
        ["slow turn", "q-jump", "q-normal"],
        "interrupt aborts only the current turn and runs the jumped item before older queue entries"
    );
    let ends: Vec<&Value> = all
        .iter()
        .filter(|entry| entry["type"] == "turn_end")
        .collect();
    assert_eq!(ends[0]["status"], "aborted");
    assert_eq!(ends[1]["status"], "completed");
    assert_eq!(ends[2]["status"], "completed");
}
