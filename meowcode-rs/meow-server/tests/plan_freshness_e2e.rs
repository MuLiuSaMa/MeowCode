//! 计划清单新鲜度端到端：轮间提醒、收尾同步闸、建清单门槛、归档与上下文回填。
//!
//! 用一个按「prompt 里的 CASE 标记 + 轮次」分派 SSE 剧本的桩 provider，验证模型
//! 实际收到的请求体、事件序列与会话落盘。

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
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

const TOKEN: &str = "plan-freshness-e2e-token";

const CASES: &[&str] = &[
    "CASE:nudge",
    "CASE:gate",
    "CASE:trivial",
    "CASE:create",
    "CASE:planmode",
    "CASE:retire",
    "CASE:ensure",
];

#[derive(Default)]
struct StubState {
    /// 每个 case 已收到的请求数（决定轮次剧本）
    rounds: Mutex<HashMap<&'static str, usize>>,
    /// 全部请求体（含 prompt 标记；case 之间用标记过滤）
    requests: Mutex<Vec<String>>,
}

fn stub_state() -> &'static StubState {
    static STATE: OnceLock<StubState> = OnceLock::new();
    STATE.get_or_init(StubState::default)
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
        unsafe {
            std::env::set_var("MEOWCODE_PROVIDERS", providers.to_string());
            std::env::set_var("MEOWCODE_PROVIDER_ID", "p");
        }
        port
    })
}

fn case_of(body: &str) -> Option<&'static str> {
    CASES.iter().copied().find(|case| body.contains(case))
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

fn calls_round(calls: &[(&str, &str, Value)]) -> String {
    let tool_calls: Vec<Value> = calls
        .iter()
        .enumerate()
        .map(|(index, (id, name, arguments))| {
            json!({
                "index": index,
                "id": id,
                "type": "function",
                "function": {"name": name, "arguments": arguments.to_string()}
            })
        })
        .collect();
    sse(&[
        json!({"choices": [{"delta": {"role": "assistant", "content": ""}}]}),
        json!({"choices": [{"delta": {"tool_calls": tool_calls}}]}),
        json!({
            "choices": [{"delta": {}, "finish_reason": "tool_calls"}],
            "usage": {"prompt_tokens": 40, "completion_tokens": 8}
        }),
    ])
}

fn text_round(text: &str) -> String {
    sse(&[
        json!({"choices": [{"delta": {"role": "assistant", "content": text}}]}),
        json!({
            "choices": [{"delta": {}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 60, "completion_tokens": 2}
        }),
    ])
}

fn plan_round(id: &str, steps: Value) -> String {
    calls_round(&[(id, "update_plan", json!({ "steps": steps }))])
}

fn writes_round(id_prefix: &str, files: &[&str]) -> String {
    let mut calls = Vec::new();
    let ids: Vec<String> = (0..files.len())
        .map(|index| format!("{id_prefix}_{index}"))
        .collect();
    for (index, file) in files.iter().enumerate() {
        calls.push((
            ids[index].as_str(),
            "write_file",
            json!({"path": file, "content": "x"}),
        ));
    }
    calls_round(&calls)
}

fn script(case: &'static str, round: usize) -> String {
    match (case, round) {
        ("CASE:nudge", 0) => plan_round(
            "nudge_plan_0",
            json!([
                {"title": "step one", "status": "in_progress"},
                {"title": "step two", "status": "pending"}
            ]),
        ),
        ("CASE:nudge", 1) => writes_round("nudge_w", &["a.txt", "b.txt"]),
        ("CASE:nudge", 2) => text_round("done"),
        ("CASE:nudge", 3) => plan_round(
            "nudge_plan_3",
            json!([
                {"title": "step one", "status": "completed"},
                {"title": "step two", "status": "completed"}
            ]),
        ),
        ("CASE:gate", 0) => plan_round(
            "gate_plan_0",
            json!([
                {"title": "only step", "status": "in_progress"}
            ]),
        ),
        ("CASE:gate", 1) => writes_round("gate_w", &["a.txt"]),
        ("CASE:trivial", 0) => writes_round("trivial_w", &["only.txt"]),
        ("CASE:create", 0) => writes_round("create_w", &["a.txt", "b.txt"]),
        ("CASE:planmode", 0) => writes_round("planmode_w", &["a.txt", "b.txt"]),
        _ => text_round("done"),
    }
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
    let state = stub_state();
    state
        .requests
        .lock()
        .expect("requests mutex")
        .push(body.clone());
    let case = case_of(&body).expect("prompt carries a CASE marker");
    let round = {
        let mut rounds = state.rounds.lock().expect("rounds mutex");
        let round = *rounds.get(case).unwrap_or(&0);
        rounds.insert(case, round + 1);
        round
    };
    let payload = script(case, round);
    let response =
        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n";
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.write_all(payload.as_bytes());
    let _ = stream.flush();
}

fn temp_root(case: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("meow-plan-freshness-{}-{case}", std::process::id()));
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

fn prepare_session(root: &Path, mode: &str, plan: Option<Value>) -> PathBuf {
    let sessions = root.join("sessions");
    let workspace = root.join("workspace");
    let path = sessions.join("session.jsonl");
    let mut session = HostSession::create(&path, workspace.to_str().expect("workspace is UTF-8"))
        .expect("create session");
    let settings = json!({ "approvalMode": "full", "mode": mode });
    session
        .store_mut()
        .append_session_settings(&JsValue::parse(&settings.to_string()).unwrap())
        .expect("append session settings");
    if let Some(plan) = plan {
        let steps = JsValue::parse(&plan.to_string()).expect("plan steps json");
        session
            .store_mut()
            .append_plan(&steps, None)
            .expect("append plan");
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

async fn post_prompt(app: &meow_server::App, message: &str) -> StatusCode {
    let request = Request::builder()
        .method("POST")
        .uri("/session/prompt")
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(json!({ "message": message }).to_string()))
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

struct TurnResult {
    events: Vec<Value>,
    entries: Vec<Value>,
    requests: Vec<String>,
}

async fn run_case(case: &'static str, mode: &str, plan: Option<Value>) -> TurnResult {
    stub_provider();
    let root = temp_root(case.trim_start_matches("CASE:"));
    let session_path = prepare_session(&root, mode, plan);
    let app = app(&root);
    let session_id = entries(&session_path)[0]["id"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let hub: std::sync::Arc<EventHub> = app.state.inner.events.clone();
    let mut subscription = hub.subscribe();

    assert_eq!(
        post_prompt(&app, case).await,
        StatusCode::ACCEPTED,
        "{case}"
    );

    let started = Instant::now();
    let mut events = Vec::new();
    loop {
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "{case}: turn timeout"
        );
        let frame = tokio::time::timeout(Duration::from_secs(10), subscription.receiver.recv())
            .await
            .expect("event timeout")
            .expect("hub still open");
        let Some(event) = event_of(frame.as_ref()) else {
            continue;
        };
        let done = event["type"] == "turn_complete" && event["sessionId"] == session_id.as_str();
        events.push(event);
        if done {
            break;
        }
    }

    let requests = stub_state()
        .requests
        .lock()
        .expect("requests mutex")
        .iter()
        .filter(|body| body.contains(case))
        .cloned()
        .collect();
    let result = TurnResult {
        events,
        entries: entries(&session_path),
        requests,
    };
    let _ = std::fs::remove_dir_all(&root);
    result
}

fn event_types(result: &TurnResult) -> Vec<&str> {
    result
        .events
        .iter()
        .filter_map(|event| event["type"].as_str())
        .collect()
}

#[tokio::test]
async fn open_plan_gets_a_round_nudge_then_the_finish_gate_asks_for_a_sync() {
    let result = run_case("CASE:nudge", "default", None).await;
    assert_eq!(
        result.events.last().unwrap()["status"],
        "completed",
        "events={:?}",
        event_types(&result)
    );
    // 4 次模型请求：建清单 → 两次写 → 收尾被拦 → 补清单 → 收尾
    assert_eq!(
        result.requests.len(),
        5,
        "requests={}",
        result.requests.len()
    );
    assert!(
        result.requests[2].contains("[plan] You have made several file changes"),
        "第三个请求应带轮间提醒"
    );
    assert!(
        result.requests[2]
            .contains(r"Current checklist (latest snapshot):\n1. [in_progress] step one"),
        "提醒应附清单快照"
    );
    assert!(
        result.requests[3].contains("[plan] The turn is ending with unfinished checklist steps"),
        "收尾闸应在补清单前拦一次"
    );
    let gate_messages = result
        .entries
        .iter()
        .filter(|entry| {
            entry["type"] == "message"
                && entry["message"]["role"] == "user"
                && entry["message"]["content"]
                    .as_str()
                    .unwrap_or_default()
                    .starts_with("[plan] The turn is ending")
        })
        .count();
    assert_eq!(gate_messages, 1, "收尾闸每回合最多一条");
    // 被拦的那轮不发 message_complete（只有最终收尾一次）
    assert_eq!(
        event_types(&result)
            .iter()
            .filter(|kind| **kind == "message_complete")
            .count(),
        1
    );
    let plan = result
        .entries
        .iter()
        .rfind(|entry| entry["type"] == "plan")
        .expect("plan entry");
    assert_eq!(plan["steps"][0]["status"], "completed");
    assert_eq!(plan["steps"][1]["status"], "completed");
}

#[tokio::test]
async fn the_finish_gate_blocks_at_most_once_per_turn() {
    let result = run_case("CASE:gate", "default", None).await;
    assert_eq!(result.events.last().unwrap()["status"], "completed");
    // update_plan → write → 文本被拦 → 文本放行
    assert_eq!(
        result.requests.len(),
        4,
        "requests={}",
        result.requests.len()
    );
    assert!(result.requests[3].contains("[plan] The turn is ending"));
    let gate_messages = result
        .entries
        .iter()
        .filter(|entry| {
            entry["type"] == "message"
                && entry["message"]["content"]
                    .as_str()
                    .unwrap_or_default()
                    .starts_with("[plan] The turn is ending")
        })
        .count();
    assert_eq!(gate_messages, 1, "不照做也不再硬拦");
}

#[tokio::test]
async fn a_single_edit_does_not_suggest_creating_a_plan() {
    let result = run_case("CASE:trivial", "default", None).await;
    assert_eq!(result.events.last().unwrap()["status"], "completed");
    assert_eq!(result.requests.len(), 2);
    for body in &result.requests {
        assert!(!body.contains("[plan] No checklist"), "单文件小修不打扰");
    }
    assert!(
        !result.entries.iter().any(|entry| entry["type"] == "plan"),
        "不会硬建清单"
    );
    assert!(
        !event_types(&result).contains(&"plan_updated"),
        "没有清单就没有 plan_updated"
    );
}

#[tokio::test]
async fn two_changes_suggest_a_checklist_once_but_never_force_one() {
    let result = run_case("CASE:create", "default", None).await;
    assert_eq!(result.events.last().unwrap()["status"], "completed");
    assert_eq!(result.requests.len(), 2);
    assert!(
        result.requests[1].contains("[plan] No checklist exists yet"),
        "两处改动后轻推一次建清单"
    );
    // 模型没建清单也照常收尾：不硬造、不收尾拦截
    assert!(
        !result.entries.iter().any(|entry| entry["type"] == "plan"),
        "不硬建清单"
    );
}

#[tokio::test]
async fn plan_mode_skips_the_create_checklist_nudge() {
    let result = run_case("CASE:planmode", "plan", None).await;
    assert_eq!(result.events.last().unwrap()["status"], "completed");
    assert_eq!(result.requests.len(), 2);
    for body in &result.requests {
        assert!(
            !body.contains("[plan] No checklist"),
            "plan 模式只交付计划文档，不催建清单"
        );
    }
}

#[tokio::test]
async fn a_finished_checklist_is_archived_at_the_next_turn() {
    let result = run_case(
        "CASE:retire",
        "default",
        Some(json!([{"title": "old a", "status": "completed"}])),
    )
    .await;
    assert_eq!(result.events.last().unwrap()["status"], "completed");
    assert!(
        result.requests[0]
            .contains("[plan] The previous checklist is fully completed and archived"),
        "首个请求应带归档注记"
    );
    let archived = result.entries.iter().any(|entry| {
        entry["type"] == "context_note"
            && entry["source"] == "plan"
            && entry["content"]
                .as_str()
                .unwrap_or_default()
                .starts_with("[plan] The previous checklist is fully completed")
    });
    assert!(archived, "归档注记要落盘");
    let plan = result
        .entries
        .iter()
        .rfind(|entry| entry["type"] == "plan")
        .expect("plan entry");
    assert_eq!(plan["steps"], json!([]), "当前清单应清空");
    assert!(
        result
            .events
            .iter()
            .any(|event| event["type"] == "plan_updated" && event["steps"] == json!([])),
        "应广播空清单让 UI 收起"
    );
}

#[tokio::test]
async fn a_plan_missing_from_history_is_restored_as_context() {
    let result = run_case(
        "CASE:ensure",
        "default",
        Some(json!([{"title": "resume me", "status": "in_progress"}])),
    )
    .await;
    assert_eq!(result.events.last().unwrap()["status"], "completed");
    assert_eq!(result.requests.len(), 1, "没有改动就不该多跑一轮");
    assert!(
        result.requests[0].contains("Runtime context: current task plan (latest snapshot"),
        "历史里看不到计划时应回填快照"
    );
    assert!(
        result.requests[0].contains("1. [in_progress] resume me"),
        "快照正文应包含当前清单"
    );
    let stored = result.entries.iter().any(|entry| {
        entry["type"] == "context_note"
            && entry["source"] == "plan"
            && entry["content"]
                .as_str()
                .unwrap_or_default()
                .starts_with("Runtime context: current task plan")
    });
    assert!(stored, "回填注记要落盘一次");
}
