//! `POST /session/prompt` 的治理接线：生产宿主真的挂上了 `Governance`。
//!
//! 比 `meow-core` 的治理回合契约（`governance_workflow.rs`，自建宿主）更进一步——这里走
//! 完整的 HTTP 路径（会话线程、`run_job` 装配、`host.tools(tool_catalog())`），验证：
//!
//! 1. **admit 进了模型工具目录**：goal 会话首轮请求的 `tools` 里带 `admit` 定义；
//! 2. **门禁真的拦**：admit 之前的 `write_file` 拿到 `Tool call not executed: governance gate — …`；
//! 3. **admit 放行**：同一回合再次 `write_file`，文件写出，`admission` 条目与
//!    `workflow_admitted` / `workflow_roadmap` 事件落位；
//! 4. **状态跨回合续存**：T1 的 run 没走完门禁链，下一条 prompt 里 `write_file` 直接放行、
//!    不需要再 admit（`runtime.ts:3917` 只清空已完成的 run）。
//!
//! 「已完成的 run 在新回合重新武装」在 `routes_prompt` 的单测里钉（T0 声明即完成）。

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

const TOKEN: &str = "prompt-governance-token";

// ---------------------------------------------------------------------------
// 桩 provider：按「本回合最后一条 user 消息之后」的工具回执推进剧本
// ---------------------------------------------------------------------------

/// 收到的请求（头 + 体，按序）；断言请求序列靠它。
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

fn tool_round(id: &str, name: &str, arguments: &str, lead: &str, tokens: u64) -> String {
    sse(&[
        json!({"choices": [{"delta": {"role": "assistant", "content": lead}}]}),
        json!({"choices": [{"delta": {"tool_calls": [{
            "index": 0,
            "id": id,
            "type": "function",
            "function": { "name": name, "arguments": arguments }
        }]}}]}),
        json!({
            "choices": [{"delta": {}, "finish_reason": "tool_calls"}],
            "usage": {"prompt_tokens": tokens, "completion_tokens": 8, "total_tokens": tokens + 8}
        }),
    ])
}

fn text_round() -> String {
    sse(&[
        json!({"choices": [{"delta": {"role": "assistant", "content": "Done."}}]}),
        json!({
            "choices": [{"delta": {}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 12, "completion_tokens": 1, "total_tokens": 13}
        }),
    ])
}

/// 本回合的尾部：最后一条**真实** user 消息之后的原文（回合内新产生的工具回执都在这里）。
///
/// `prepareNextTurn` 会在工具回执之后再插一条 `[workflow]` / `[plan]` 的 user 提醒
/// （`runtime.ts:5576`，条件是 `enableTaskTool && workflow.active && governanceApplies()`），
/// 剧本判断「模型看到了什么回执」必须跳过这类注入。
fn turn_tail(body: &str) -> &str {
    let mut chosen = None;
    for (at, _) in body.match_indices("\"role\":\"user\"") {
        let after = &body[at..];
        let injected = after.starts_with("\"role\":\"user\",\"content\":\"[workflow]")
            || after.starts_with("\"role\":\"user\",\"content\":\"[plan]");
        if !injected {
            chosen = Some(at);
        }
    }
    chosen.map(|at| &body[at..]).unwrap_or(body)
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
    // 回合结束后会自动发一条辅助标题请求：它不是本回合的模型轮次，不记进请求序列。
    if body.contains("Generate a concise title for this coding session.") {
        let payload = sse(&[
            json!({"choices": [{"delta": {"role": "assistant", "content": "{\"title\":\"Gov\"}"}}]}),
            json!({"choices": [{"delta": {}, "finish_reason": "stop"}]}),
        ]);
        let response = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncache-control: no-cache\r\nconnection: close\r\n\r\n{payload}"
        );
        let _ = stream.write_all(response.as_bytes());
        let _ = stream.flush();
        return;
    }
    requests()
        .lock()
        .expect("requests mutex")
        .push(body.clone());
    // call id 必须每次唯一：同一个 callId 的第二条回执会被 `repairToolPairs` 当成旧版
    // 裁剪留下的重复结果而丢弃（与 Node 一致），回合就永远等不到配对。
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let tail = turn_tail(&body);
    let payload = match tail.rfind("\"role\":\"tool\"").map(|at| &tail[at..]) {
        // 还没有本回合的回执：先试一次写（goal 会话会被门禁拦下）
        None => tool_round(
            &format!("w{id}"),
            "write_file",
            r#"{"path":"gov.txt","content":"final\n"}"#,
            "Writing.",
            40,
        ),
        // 模型看到门禁拦截 → 补一次 admit
        Some(receipt) if receipt.contains("governance gate") => tool_round(
            &format!("a{id}"),
            "admit",
            r#"{"tier":"T1","task_shape":"write the gov file"}"#,
            "Admitting.",
            60,
        ),
        // admit 放行 → 再写一次
        Some(receipt) if receipt.contains("Governed run admitted") => tool_round(
            &format!("w{id}"),
            "write_file",
            r#"{"path":"gov.txt","content":"final\n"}"#,
            "Writing.",
            40,
        ),
        // 写入的回执 → 文本收尾
        Some(_) => text_round(),
    };
    let response = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncache-control: no-cache\r\nconnection: close\r\n\r\n{payload}"
    );
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
}

// ---------------------------------------------------------------------------
// 临时根 / 会话 / app
// ---------------------------------------------------------------------------

fn temp_root(case: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "meow-prompt-governance-{}-{case}",
        std::process::id()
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
        version: "1.7.0".to_owned(),
        workspace: root.join("workspace"),
        home_dir: root.join("home"),
    })
}

/// 造一个「当前会话」：`approvalMode` 走 auto（不触发审批），`mode` 决定治理是否武装。
fn prepare_session(root: &Path, mode: &str) -> PathBuf {
    let sessions = root.join("sessions");
    let workspace = root.join("workspace");
    let path = sessions.join("session.jsonl");
    let mut session = HostSession::create(&path, workspace.to_str().expect("workspace is UTF-8"))
        .expect("create session");
    let settings = JsValue::parse(&json!({ "approvalMode": "auto", "mode": mode }).to_string())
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

// ---------------------------------------------------------------------------
// 观测
// ---------------------------------------------------------------------------

fn entries(path: &Path) -> Vec<Value> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter(|line| !line.trim().is_empty())
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

fn session_id_of(path: &Path) -> String {
    let header = entries(path).first().cloned().expect("session header");
    header["id"].as_str().expect("header id").to_owned()
}

fn events(hub: &EventHub) -> Vec<Value> {
    let subscription = hub.subscribe();
    subscription
        .replay
        .iter()
        .filter_map(|frame| {
            frame
                .frame
                .as_ref()
                .lines()
                .find_map(|line| line.strip_prefix("data: "))
                .and_then(|payload| serde_json::from_str::<Value>(payload).ok())
        })
        .collect()
}

/// 等某条会话的第 `count` 个 `turn_complete`（回合在会话线程里跑，HTTP 早就回了 202）。
async fn wait_for_turn_completes(hub: &EventHub, session_id: &str, count: usize) -> Vec<Value> {
    for _ in 0..600 {
        let all = events(hub);
        let done = all
            .iter()
            .filter(|event| event["type"] == "turn_complete" && event["sessionId"] == session_id)
            .count();
        if done >= count {
            return all;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let all = events(hub);
    panic!(
        "only {count} turn_complete events wanted, got {};\nevents: {:?}",
        all.iter()
            .filter(|event| event["type"] == "turn_complete")
            .count(),
        all.iter()
            .map(|event| event["type"].as_str().unwrap_or("?"))
            .collect::<Vec<_>>()
    );
}

async fn wait_for_requests(count: usize) -> Vec<String> {
    for _ in 0..600 {
        let current = recorded_requests();
        if current.len() >= count {
            return current;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!(
        "only {} provider requests after waiting for {count}",
        recorded_requests().len()
    );
}

// ---------------------------------------------------------------------------
// 端到端：goal 会话里 write_file 被拦 → admit → 放行；下一回合续同一张图
// ---------------------------------------------------------------------------

#[tokio::test]
async fn governance_is_wired_into_the_production_host() {
    // 两个场景共用同一个桩与同一份请求日志：顺序跑，各自从头记。
    goal_sessions_gate_mutations_until_admitted_and_keep_the_run_across_turns().await;
    default_mode_sessions_are_not_gated().await;
}

async fn goal_sessions_gate_mutations_until_admitted_and_keep_the_run_across_turns() {
    stub_provider();
    requests().lock().expect("requests mutex").clear();
    let root = temp_root("goal");
    let session_path = prepare_session(&root, "goal");
    let app = app(&root);

    // ── 回合 1：拦 → admit → 放行 ──
    let (status, text) = post(&app, "/session/prompt", &json!({ "message": "govern it" })).await;
    assert_eq!(u16::from(status), 202, "prompt status: {text}");
    let session_id = session_id_of(&session_path);
    let hub = &app.state.inner.events;
    let all = wait_for_turn_completes(hub, &session_id, 1).await;
    let first = all
        .iter()
        .find(|event| event["type"] == "turn_complete" && event["sessionId"] == session_id)
        .expect("turn 1 complete");
    assert_eq!(first["status"], "completed", "turn 1 status");

    let written =
        std::fs::read_to_string(root.join("workspace").join("gov.txt")).expect("gov.txt exists");
    assert_eq!(written, "final\n", "the gated write landed after admit");

    let sent = wait_for_requests(4).await;
    assert_eq!(sent.len(), 4, "turn 1 is exactly 4 model requests");
    // 轮 1 的工具目录里带 admit 定义（治理开启 → host.tools 追加）
    assert!(
        turn_tail(&sent[0]).contains("\"name\":\"admit\"")
            && turn_tail(&sent[0]).contains("Admit a governed task"),
        "admit definition is in the tool catalog"
    );
    // 轮 2 带着门禁拦截的回执；轮 4 带着 write_file 的回执
    assert!(
        turn_tail(&sent[1]).contains("governance gate"),
        "round 2 carries the gate rejection"
    );
    let tail = turn_tail(&sent[3]);
    assert!(
        tail.contains("gov.txt (6 bytes)"),
        "round 4 carries the write receipt; tail: {}",
        tail.chars().take(600).collect::<String>()
    );

    // admission 条目落盘，workflow 事件已广播
    let all_entries = entries(&session_path);
    let admission = all_entries
        .iter()
        .find(|entry| entry["type"] == "admission")
        .expect("admission entry");
    assert_eq!(
        admission["taskShape"], "write the gov file",
        "admission shape"
    );
    for kind in ["workflow_admitted", "workflow_roadmap"] {
        assert!(
            all.iter().any(|event| event["type"] == kind),
            "{kind} event was broadcast"
        );
    }

    // ── 回合 2：run 还活跃（T1 的门禁链没走完），不清空、不需要再 admit ──
    std::fs::remove_file(root.join("workspace").join("gov.txt")).expect("remove gov.txt");
    let (status, text) = post(&app, "/session/prompt", &json!({ "message": "again" })).await;
    assert_eq!(u16::from(status), 202, "second prompt status: {text}");
    wait_for_turn_completes(hub, &session_id, 2).await;
    let sent = wait_for_requests(6).await;
    assert_eq!(sent.len(), 6, "turn 2 is exactly 2 model requests");
    // 回合 2 的第一次 write_file 直接放行：本回合的尾部没有门禁回执，直接是写入回执
    let tail = turn_tail(&sent[5]);
    assert!(
        !tail.contains("governance gate"),
        "turn 2 is not gated again"
    );
    assert!(
        tail.contains("gov.txt (6 bytes)"),
        "turn 2 wrote the file without re-admitting"
    );
    assert!(
        std::fs::read_to_string(root.join("workspace").join("gov.txt")).expect("gov.txt exists")
            == "final\n",
        "the second write landed"
    );
    assert_eq!(
        entries(&session_path)
            .iter()
            .filter(|entry| entry["type"] == "admission")
            .count(),
        1,
        "the active run carried over: no second admission"
    );
}

// ---------------------------------------------------------------------------
// 对照：default 会话不武装门禁
// ---------------------------------------------------------------------------

async fn default_mode_sessions_are_not_gated() {
    stub_provider();
    requests().lock().expect("requests mutex").clear();
    let root = temp_root("default");
    let session_path = prepare_session(&root, "default");
    let app = app(&root);

    let (status, text) = post(&app, "/session/prompt", &json!({ "message": "just write" })).await;
    assert_eq!(u16::from(status), 202, "prompt status: {text}");
    let session_id = session_id_of(&session_path);
    wait_for_turn_completes(&app.state.inner.events, &session_id, 1).await;

    let written =
        std::fs::read_to_string(root.join("workspace").join("gov.txt")).expect("gov.txt exists");
    assert_eq!(written, "final\n", "the write landed without gating");
    let sent = wait_for_requests(2).await;
    let tail = turn_tail(&sent[1]);
    assert!(
        !tail.contains("governance gate"),
        "default sessions never see the gate"
    );
    assert!(
        tail.contains("gov.txt (6 bytes)"),
        "round 2 carries the write receipt; tail: {}",
        tail.chars().take(600).collect::<String>()
    );
    // admit 定义仍挂在工具目录（governance != "off"），但会话里没有 admission 条目
    assert!(
        turn_tail(&sent[0]).contains("\"name\":\"admit\""),
        "admit stays in the catalog"
    );
    assert!(
        entries(&session_path)
            .iter()
            .all(|entry| entry["type"] != "admission"),
        "no admission entries in a default session"
    );
}
