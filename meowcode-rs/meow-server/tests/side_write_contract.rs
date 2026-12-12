//! `/side/session/*` 写侧 14 条路由的端到端契约：
//! `new` / `prompt` / `queue/{remove,reorder,edit}` / `steer` / `abort` /
//! `approval/response` / `model` / `permissions`（GET+PUT）/ `mode` / `context` / `compact`。
//!
//! 期望值不是手写猜测：错误码 / 文案 / 响应体键序来自真实 Node 服务端的录制
//! （`dist/server/server.js` 起在临时 sessions 目录上，逐条请求打印原文），
//! 回合 / 排队用例另外用一个慢速 SSE 桩 provider 让 Node 的 `sideRuntime` 真正忙起来。
//! Node 出处与录制命令见 `routes_side_write.rs` 模块文档与 handoff。
//!
//! 一条 `#[tokio::test]` 顺序跑完：环境变量（`MEOWCODE_PROVIDERS`）与进程级侧 runtime
//! 都是全局状态，并发跑会互相串台。

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use axum::body::Body;
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use http_body_util::BodyExt;
use meow_server::config::Config;
use serde_json::{Value, json};
use tower::ServiceExt;

const TOKEN: &str = "side-write-contract-token";

// ---------------------------------------------------------------------------
// 慢速 SSE 桩 provider（与 tests/prompt_queue.rs 同一套）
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

fn serve_provider(mut stream: TcpStream) {
    // 第一条慢回合开始后，后续回合也一律慢速：`steer` 会立刻把下一条排队项顶到
    // 队首开跑，若它秒回，`new.while-running` / `compact.while-running` 就可能在
    // 断言前看到 running=false。慢速桩让「运行中」保持到断言完成。
    static SLOW_FROM_NOW: AtomicBool = AtomicBool::new(false);
    let Some(body) = read_request(&mut stream) else {
        return;
    };
    if body.contains("slow turn") {
        SLOW_FROM_NOW.store(true, Ordering::SeqCst);
    }
    if !SLOW_FROM_NOW.load(Ordering::SeqCst) {
        let _ = stream.write_all(
            b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncache-control: no-cache\r\nconnection: close\r\n\r\n\
              data: {\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":\"Done.\"}}]}\n\n\
              data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":12,\"completion_tokens\":1,\"total_tokens\":13}}\n\n\
              data: [DONE]\n\n",
        );
        let _ = stream.flush();
        return;
    }
    let _ = stream.write_all(
        b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncache-control: no-cache\r\nconnection: close\r\n\r\n",
    );
    let _ = stream.flush();
    // 持续 15s，足够覆盖队列 / steer / abort / new-busy 的断言。
    for _ in 0..150 {
        std::thread::sleep(Duration::from_millis(100));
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

// ---------------------------------------------------------------------------
// 环境 / 临时树 / 请求
// ---------------------------------------------------------------------------

fn use_providers(port: u16, with_disabled: bool) {
    let mut providers = vec![json!({
        "id": "p",
        "name": "Stub",
        "protocol": "openai-chat-completions",
        "baseUrl": format!("http://127.0.0.1:{port}/v1"),
        "apiKey": "contract-key",
        "model": "m",
        "contextWindow": 128000,
        "maxTokens": 4096,
    })];
    if with_disabled {
        providers.insert(0, json!({ "id": "d", "model": "md", "enabled": false }));
    }
    unsafe {
        std::env::set_var("MEOWCODE_PROVIDERS", Value::Array(providers).to_string());
        std::env::set_var(
            "MEOWCODE_PROVIDER_ID",
            if with_disabled { "d" } else { "p" },
        );
        std::env::remove_var("MEOWCODE_MAGPIE_FILE");
        std::env::remove_var("MEOWCODE_PROVIDER_PREFS");
    }
}

fn use_no_providers() {
    unsafe {
        std::env::set_var("MEOWCODE_PROVIDERS", "[]");
        std::env::set_var("MEOWCODE_PROVIDER_ID", "");
        std::env::remove_var("MEOWCODE_MAGPIE_FILE");
        std::env::remove_var("MEOWCODE_PROVIDER_PREFS");
    }
}

fn temp_root(case: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("meow-side-write-{}-{case}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("sessions")).expect("create sessions dir");
    std::fs::create_dir_all(dir.join("workspace")).expect("create workspace dir");
    dir
}

fn build_app(root: &Path) -> meow_server::App {
    meow_server::build(&Config {
        token: TOKEN.to_owned(),
        port: 0,
        sessions_dir: root.join("sessions"),
        version: "1.7.0".to_owned(),
        workspace: root.join("workspace"),
        home_dir: root.join("home"),
    })
}

async fn send(
    app: &meow_server::App,
    method: Method,
    path: &str,
    body: Option<&Value>,
) -> (StatusCode, HeaderMap, String) {
    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"));
    let bytes = match body {
        Some(value) => {
            builder = builder.header(header::CONTENT_TYPE, "application/json");
            serde_json::to_vec(value).expect("body serializes")
        }
        None => Vec::new(),
    };
    let response = app
        .router
        .clone()
        .oneshot(builder.body(Body::from(bytes)).expect("build request"))
        .await
        .expect("router responds");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("body collects")
        .to_bytes();
    (
        status,
        headers,
        String::from_utf8_lossy(&bytes).into_owned(),
    )
}

fn assert_exact(name: &str, actual: (StatusCode, HeaderMap, String), status: u16, body: &str) {
    let (actual_status, headers, text) = actual;
    assert_eq!(actual_status.as_u16(), status, "{name}: status");
    assert_eq!(
        headers
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("application/json; charset=utf-8"),
        "{name}: content-type"
    );
    assert_eq!(
        headers
            .get(header::CACHE_CONTROL)
            .and_then(|value| value.to_str().ok()),
        Some("no-store"),
        "{name}: cache-control"
    );
    assert_eq!(text, body, "{name}: body drifted");
}

fn error_body(code: &str, message: &str) -> String {
    json!({ "error": { "code": code, "message": message } }).to_string()
}

fn entries(path: &Path) -> Vec<Value> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter(|line| !line.trim().is_empty())
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

fn session_header_id(path: &Path) -> String {
    entries(path).first().expect("session header")["id"]
        .as_str()
        .expect("header id")
        .to_owned()
}

async fn wait_for_entry(path: &Path, kind: &str, count: usize) {
    for _ in 0..400 {
        let current = entries(path);
        if current.iter().filter(|entry| entry["type"] == kind).count() >= count {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("no {count} {kind} entries in {}", path.display());
}

fn created_session(body: &str) -> (String, String, String) {
    let value: Value = serde_json::from_str(body).expect("new session body is JSON");
    (
        value["id"].as_str().expect("id").to_owned(),
        value["cwd"].as_str().expect("cwd").to_owned(),
        value["filePath"].as_str().expect("filePath").to_owned(),
    )
}

// ---------------------------------------------------------------------------
// 契约
// ---------------------------------------------------------------------------

#[tokio::test]
async fn side_write_routes_match_the_node_recording() {
    let port = stub_provider();

    // ── 1. 没有侧会话时的校验分支（providers 为空，contextWindow = null） ──
    use_no_providers();
    let root = temp_root("no-session");
    let app = build_app(&root);

    assert_exact(
        "prompt.empty",
        send(&app, Method::POST, "/side/session/prompt", Some(&json!({}))).await,
        400,
        &error_body("invalid_request", "message must be a non-empty string"),
    );
    assert_exact(
        "prompt.no-session",
        send(
            &app,
            Method::POST,
            "/side/session/prompt",
            Some(&json!({ "message": "hi" })),
        )
        .await,
        409,
        &error_body("no_session", "No active side session. Create one first."),
    );
    assert_exact(
        "queue.remove.missing-id",
        send(
            &app,
            Method::POST,
            "/side/session/queue/remove",
            Some(&json!({})),
        )
        .await,
        400,
        &error_body("invalid_request", "id must be a non-empty string"),
    );
    assert_exact(
        "queue.remove.not-queued",
        send(
            &app,
            Method::POST,
            "/side/session/queue/remove",
            Some(&json!({ "id": "x" })),
        )
        .await,
        404,
        &error_body("not_queued", "Queued prompt not found."),
    );
    assert_exact(
        "queue.reorder.bad-before",
        send(
            &app,
            Method::POST,
            "/side/session/queue/reorder",
            Some(&json!({ "id": "x", "beforeId": "" })),
        )
        .await,
        400,
        &error_body("invalid_request", "beforeId must be a string or null"),
    );
    assert_exact(
        "queue.reorder.not-queued",
        send(
            &app,
            Method::POST,
            "/side/session/queue/reorder",
            Some(&json!({ "id": "x" })),
        )
        .await,
        404,
        &error_body("not_queued", "Queued prompt not found."),
    );
    assert_exact(
        "queue.edit.empty-message",
        send(
            &app,
            Method::POST,
            "/side/session/queue/edit",
            Some(&json!({ "id": "x", "message": "  " })),
        )
        .await,
        400,
        &error_body("invalid_request", "message must be a non-empty string"),
    );
    assert_exact(
        "queue.edit.not-queued",
        send(
            &app,
            Method::POST,
            "/side/session/queue/edit",
            Some(&json!({ "id": "x", "message": "m" })),
        )
        .await,
        404,
        &error_body("not_queued", "Queued prompt not found."),
    );
    assert_exact(
        "steer.not-queued",
        send(
            &app,
            Method::POST,
            "/side/session/steer",
            Some(&json!({ "id": "x" })),
        )
        .await,
        409,
        &error_body("not_steerable", "Queued prompt not found."),
    );
    assert_exact(
        "abort.idle",
        send(&app, Method::POST, "/side/session/abort", None).await,
        200,
        &json!({ "success": true }).to_string(),
    );
    assert_exact(
        "permissions.get",
        send(&app, Method::GET, "/side/session/permissions", None).await,
        200,
        &json!({ "mode": "auto" }).to_string(),
    );
    assert_exact(
        "permissions.bad",
        send(
            &app,
            Method::PUT,
            "/side/session/permissions",
            Some(&json!({})),
        )
        .await,
        400,
        &error_body(
            "invalid_request",
            "mode must be \"read-only\", \"ask\", \"auto\", or \"full\", got undefined",
        ),
    );
    assert_exact(
        "permissions.number",
        send(
            &app,
            Method::PUT,
            "/side/session/permissions",
            Some(&json!({ "mode": 5 })),
        )
        .await,
        400,
        &error_body(
            "invalid_request",
            "mode must be \"read-only\", \"ask\", \"auto\", or \"full\", got 5",
        ),
    );
    assert_exact(
        "permissions.default",
        send(
            &app,
            Method::PUT,
            "/side/session/permissions",
            Some(&json!({ "mode": "default" })),
        )
        .await,
        200,
        &json!({ "mode": "ask" }).to_string(),
    );
    assert_exact(
        "permissions.get.after",
        send(&app, Method::GET, "/side/session/permissions", None).await,
        200,
        &json!({ "mode": "ask" }).to_string(),
    );
    assert_exact(
        "mode.bad",
        send(&app, Method::PUT, "/side/session/mode", Some(&json!({}))).await,
        400,
        &error_body(
            "invalid_request",
            "mode must be \"default\", \"plan\", or \"goal\", got undefined",
        ),
    );
    assert_exact(
        "mode.plan",
        send(
            &app,
            Method::PUT,
            "/side/session/mode",
            Some(&json!({ "mode": "plan" })),
        )
        .await,
        200,
        &json!({ "mode": "plan" }).to_string(),
    );
    assert_exact(
        "model.empty",
        send(&app, Method::PUT, "/side/session/model", Some(&json!({}))).await,
        200,
        &json!({ "success": true }).to_string(),
    );
    assert_exact(
        "model.unknown",
        send(
            &app,
            Method::PUT,
            "/side/session/model",
            Some(&json!({ "provider": "nope" })),
        )
        .await,
        400,
        &error_body("invalid_request", "Unknown provider: nope"),
    );
    assert_exact(
        "model.missing-provider",
        send(
            &app,
            Method::PUT,
            "/side/session/model",
            Some(&json!({ "modelId": "m" })),
        )
        .await,
        400,
        &error_body("invalid_request", "Unknown provider: "),
    );
    assert_exact(
        "context.no-session",
        send(&app, Method::GET, "/side/session/context", None).await,
        200,
        &json!({
            "contextWindow": null,
            "usedTokens": 0,
            "source": "estimate",
            "breakdown": { "system": 0, "tools": 0, "skills": 0, "messages": 0, "other": 0 },
            "skillCount": 0,
            "messageDetail": null,
            "recommendedCompaction": false
        })
        .to_string(),
    );
    assert_exact(
        "compact.no-session",
        send(&app, Method::POST, "/side/session/compact", None).await,
        400,
        &error_body(
            "invalid_request",
            "No active session. Create a session first.",
        ),
    );
    assert_exact(
        "approval.empty",
        send(
            &app,
            Method::POST,
            "/side/approval/response",
            Some(&json!({})),
        )
        .await,
        200,
        &json!({ "success": true }).to_string(),
    );
    let _ = std::fs::remove_dir_all(&root);

    // ── 2. 新建会话 / 权限 / 模式 / 模型落盘（provider p 启用、d 停用） ──
    use_providers(port, true);
    let root = temp_root("session-config");
    let workspace = root.join("workspace");
    let app = build_app(&root);
    let (status, _, body) = send(
        &app,
        Method::POST,
        "/side/session/new",
        Some(&json!({ "cwd": workspace.to_string_lossy() })),
    )
    .await;
    assert_eq!(status.as_u16(), 200, "new: {body}");
    let (id, cwd, file_path) = created_session(&body);
    let resolved_cwd = meow_store::js::resolve_path(&workspace.to_string_lossy()).unwrap();
    assert_eq!(cwd, resolved_cwd, "new cwd is resolved");
    let expected_new = format!(
        "{{\"id\":{},\"cwd\":{},\"filePath\":{},\"providerId\":\"p\"}}",
        serde_json::to_string(&id).unwrap(),
        serde_json::to_string(&resolved_cwd).unwrap(),
        serde_json::to_string(&file_path).unwrap()
    );
    assert_eq!(body, expected_new, "new session body drifted");
    assert!(Path::new(&file_path).is_file(), "session file exists");
    let state_text =
        std::fs::read_to_string(root.join("sessions").join("state.json")).expect("state.json");
    let state: Value = serde_json::from_str(&state_text).expect("state json");
    assert_eq!(
        state["sideLastSessionFile"].as_str(),
        Some(file_path.as_str()),
        "sideLastSessionFile points at the new session"
    );

    assert_exact(
        "permissions.put.default",
        send(
            &app,
            Method::PUT,
            "/side/session/permissions",
            Some(&json!({ "mode": "default" })),
        )
        .await,
        200,
        &json!({ "mode": "ask" }).to_string(),
    );
    let settings = entries(Path::new(&file_path))
        .into_iter()
        .find(|entry| entry["type"] == "session_settings")
        .expect("approval settings line");
    assert_eq!(
        settings.to_string(),
        json!({
            "type": "session_settings",
            "id": settings["id"],
            "parentId": null,
            "timestamp": settings["timestamp"],
            "approvalMode": "ask",
            "providerId": "p",
            "model": "m"
        })
        .to_string(),
        "approval settings key order"
    );

    assert_exact(
        "mode.put.plan",
        send(
            &app,
            Method::PUT,
            "/side/session/mode",
            Some(&json!({ "mode": "plan" })),
        )
        .await,
        200,
        &json!({ "mode": "plan" }).to_string(),
    );
    let all = entries(Path::new(&file_path));
    let plan_settings = all
        .iter()
        .find(|entry| entry["type"] == "session_settings" && entry["mode"] == "plan")
        .expect("mode plan settings");
    assert_eq!(plan_settings["mode"].as_str(), Some("plan"));
    let note = all
        .iter()
        .find(|entry| entry["type"] == "context_note")
        .expect("plan mode note");
    let content = note["content"].as_str().expect("note content");
    assert!(
        content.starts_with(
            "Runtime context: [mode] plan (supersedes earlier mode notes):\nPlan mode is active for this session."
        ),
        "mode note text drifted: {content}"
    );
    assert_eq!(note["source"].as_str(), Some("plan"));

    assert_exact(
        "mode.put.default",
        send(
            &app,
            Method::PUT,
            "/side/session/mode",
            Some(&json!({ "mode": "default" })),
        )
        .await,
        200,
        &json!({ "mode": "default" }).to_string(),
    );
    let all = entries(Path::new(&file_path));
    assert_eq!(
        all.iter()
            .filter(|entry| entry["type"] == "context_note")
            .count(),
        1,
        "default mode does not add another note"
    );
    assert!(
        all.iter().any(|entry| entry["type"] == "session_settings"
            && entry["mode"].as_str() == Some("default")),
        "mode default is persisted"
    );

    assert_exact(
        "model.disabled",
        send(
            &app,
            Method::PUT,
            "/side/session/model",
            Some(&json!({ "provider": "d" })),
        )
        .await,
        400,
        &error_body("invalid_request", "Provider is disabled: d"),
    );
    assert_exact(
        "model.disabled-with-model",
        send(
            &app,
            Method::PUT,
            "/side/session/model",
            Some(&json!({ "provider": "d", "modelId": "m9" })),
        )
        .await,
        200,
        &json!({ "success": true }).to_string(),
    );
    assert_exact(
        "model.set",
        send(
            &app,
            Method::PUT,
            "/side/session/model",
            Some(&json!({ "provider": "p", "modelId": "m9" })),
        )
        .await,
        200,
        &json!({ "success": true }).to_string(),
    );
    assert_exact(
        "model.effort",
        send(
            &app,
            Method::PUT,
            "/side/session/model",
            Some(&json!({ "provider": "p", "reasoningEffort": "high" })),
        )
        .await,
        200,
        &json!({ "success": true }).to_string(),
    );
    // 第一条带 model 的 session_settings 是 PUT permissions 落的那条（approvalMode 同对象），
    // 后面三条才是 model 路由的三次落盘。
    let model_lines: Vec<Value> = entries(Path::new(&file_path))
        .into_iter()
        .filter(|entry| entry["type"] == "session_settings" && entry.get("model").is_some())
        .skip(1)
        .collect();
    // disabled-with-model：setModel 改 d，但 activeProvider 回退到启用的 p（Node 实测）。
    assert_eq!(model_lines[0]["providerId"].as_str(), Some("p"));
    assert_eq!(model_lines[0]["model"].as_str(), Some("m"));
    assert_eq!(model_lines[1]["providerId"].as_str(), Some("p"));
    assert_eq!(model_lines[1]["model"].as_str(), Some("m9"));
    assert_eq!(model_lines[2]["providerId"].as_str(), Some("p"));
    assert_eq!(model_lines[2]["model"].as_str(), Some("m9"));
    assert_eq!(model_lines[2]["reasoningEffort"].as_str(), Some("high"));
    let _ = std::fs::remove_dir_all(&root);

    // ── 3. 回合运行中的排队 / 排序 / 编辑 / 插话 / 中止 ──
    use_providers(port, false);
    let root = temp_root("queue");
    let workspace = root.join("workspace");
    let app = build_app(&root);
    let (_, _, body) = send(
        &app,
        Method::POST,
        "/side/session/new",
        Some(&json!({ "cwd": workspace.to_string_lossy() })),
    )
    .await;
    let (_, _, file_path) = created_session(&body);
    let session_path = PathBuf::from(&file_path);
    let session_id = session_header_id(&session_path);

    assert_exact(
        "prompt.slow",
        send(
            &app,
            Method::POST,
            "/side/session/prompt",
            Some(&json!({ "message": "slow turn" })),
        )
        .await,
        202,
        &json!({ "accepted": true }).to_string(),
    );
    wait_for_entry(&session_path, "turn_start", 1).await;

    for (name, text, queue_id) in [
        ("prompt.one", "one", "q1"),
        ("prompt.two", "two", "q2"),
        ("prompt.three", "three", "q3"),
    ] {
        assert_exact(
            name,
            send(
                &app,
                Method::POST,
                "/side/session/prompt",
                Some(&json!({ "message": text, "queueId": queue_id })),
            )
            .await,
            202,
            &json!({ "accepted": true }).to_string(),
        );
    }
    assert_exact(
        "queue.reorder",
        send(
            &app,
            Method::POST,
            "/side/session/queue/reorder",
            Some(&json!({ "id": "q3", "beforeId": "q1" })),
        )
        .await,
        200,
        &json!({
            "reordered": true,
            "queuedPrompts": [
                { "id": "q3", "text": "three" },
                { "id": "q1", "text": "one" },
                { "id": "q2", "text": "two" }
            ]
        })
        .to_string(),
    );
    assert_exact(
        "queue.reorder.missing-anchor",
        send(
            &app,
            Method::POST,
            "/side/session/queue/reorder",
            Some(&json!({ "id": "q2", "beforeId": "nope" })),
        )
        .await,
        404,
        &error_body("not_queued", "Queued prompt not found."),
    );
    assert_exact(
        "queue.reorder.self",
        send(
            &app,
            Method::POST,
            "/side/session/queue/reorder",
            Some(&json!({ "id": "q3", "beforeId": "q3" })),
        )
        .await,
        200,
        &json!({
            "reordered": true,
            "queuedPrompts": [
                { "id": "q3", "text": "three" },
                { "id": "q1", "text": "one" },
                { "id": "q2", "text": "two" }
            ]
        })
        .to_string(),
    );
    assert_exact(
        "queue.edit",
        send(
            &app,
            Method::POST,
            "/side/session/queue/edit",
            Some(&json!({ "id": "q2", "message": "two edited" })),
        )
        .await,
        200,
        &json!({
            "edited": true,
            "queuedPrompts": [
                { "id": "q3", "text": "three" },
                { "id": "q1", "text": "one" },
                { "id": "q2", "text": "two edited" }
            ]
        })
        .to_string(),
    );
    assert_exact(
        "queue.edit.missing",
        send(
            &app,
            Method::POST,
            "/side/session/queue/edit",
            Some(&json!({ "id": "zzz", "message": "x" })),
        )
        .await,
        404,
        &error_body("not_queued", "Queued prompt not found."),
    );
    assert_exact(
        "queue.remove",
        send(
            &app,
            Method::POST,
            "/side/session/queue/remove",
            Some(&json!({ "id": "q1" })),
        )
        .await,
        200,
        &json!({ "removed": true }).to_string(),
    );
    assert_exact(
        "queue.remove.again",
        send(
            &app,
            Method::POST,
            "/side/session/queue/remove",
            Some(&json!({ "id": "q1" })),
        )
        .await,
        404,
        &error_body("not_queued", "Queued prompt not found."),
    );
    assert_exact(
        "steer.running",
        send(
            &app,
            Method::POST,
            "/side/session/steer",
            Some(&json!({ "id": "q2" })),
        )
        .await,
        200,
        &json!({ "ok": true }).to_string(),
    );
    assert_exact(
        "steer.missing",
        send(
            &app,
            Method::POST,
            "/side/session/steer",
            Some(&json!({ "id": "nope" })),
        )
        .await,
        409,
        &error_body("not_steerable", "Queued prompt not found."),
    );
    assert_exact(
        "new.while-running",
        send(&app, Method::POST, "/side/session/new", Some(&json!({}))).await,
        409,
        &error_body("session_busy", "侧边对话还在生成，请先停止它。"),
    );
    assert_exact(
        "compact.while-running",
        send(&app, Method::POST, "/side/session/compact", None).await,
        400,
        &error_body("invalid_request", "A turn is already running."),
    );
    assert_exact(
        "abort.running",
        send(&app, Method::POST, "/side/session/abort", None).await,
        200,
        &json!({ "success": true }).to_string(),
    );
    assert_exact(
        "queue.remove.after-abort",
        send(
            &app,
            Method::POST,
            "/side/session/queue/remove",
            Some(&json!({ "id": "q3" })),
        )
        .await,
        404,
        &error_body("not_queued", "Queued prompt not found."),
    );
    assert_exact(
        "steer.after-abort",
        send(
            &app,
            Method::POST,
            "/side/session/steer",
            Some(&json!({ "id": "q3" })),
        )
        .await,
        409,
        &error_body("not_steerable", "Queued prompt not found."),
    );
    let _ = std::fs::remove_dir_all(&root);

    // ── 4. 空闲但队列非空：Node 里只存在于「回合结束 → 排空」之间的竞态窗口 ──
    //    HTTP 没有入口能造出它，这里用模块公开的队列句柄直接把条目放进去（见 handoff）。
    use_providers(port, false);
    let root = temp_root("idle-queue");
    let workspace = root.join("workspace");
    let app = build_app(&root);
    let (_, _, body) = send(
        &app,
        Method::POST,
        "/side/session/new",
        Some(&json!({ "cwd": workspace.to_string_lossy() })),
    )
    .await;
    let (_, _, file_path) = created_session(&body);
    let session_path = PathBuf::from(&file_path);
    let queue = meow_server::routes_side_write::side_queue(&session_path);
    queue.push(
        Some("q1".to_owned()),
        "one".to_owned(),
        Vec::new(),
        Vec::new(),
    );
    queue.push(
        Some("q2".to_owned()),
        "two".to_owned(),
        Vec::new(),
        Vec::new(),
    );

    assert_exact(
        "idle.reorder",
        send(
            &app,
            Method::POST,
            "/side/session/queue/reorder",
            Some(&json!({ "id": "q2", "beforeId": "q1" })),
        )
        .await,
        200,
        &json!({
            "reordered": true,
            "queuedPrompts": [
                { "id": "q2", "text": "two" },
                { "id": "q1", "text": "one" }
            ]
        })
        .to_string(),
    );
    assert_exact(
        "idle.edit",
        send(
            &app,
            Method::POST,
            "/side/session/queue/edit",
            Some(&json!({ "id": "q1", "message": "one edited" })),
        )
        .await,
        200,
        &json!({
            "edited": true,
            "queuedPrompts": [
                { "id": "q2", "text": "two" },
                { "id": "q1", "text": "one edited" }
            ]
        })
        .to_string(),
    );
    assert_exact(
        "idle.remove",
        send(
            &app,
            Method::POST,
            "/side/session/queue/remove",
            Some(&json!({ "id": "q1" })),
        )
        .await,
        200,
        &json!({ "removed": true }).to_string(),
    );
    assert_exact(
        "idle.steer.no-turn",
        send(
            &app,
            Method::POST,
            "/side/session/steer",
            Some(&json!({ "id": "q2" })),
        )
        .await,
        409,
        &error_body("not_steerable", "No active turn to steer."),
    );
    assert_exact(
        "idle.abort",
        send(&app, Method::POST, "/side/session/abort", None).await,
        200,
        &json!({ "success": true }).to_string(),
    );
    assert_exact(
        "idle.remove.after-abort",
        send(
            &app,
            Method::POST,
            "/side/session/queue/remove",
            Some(&json!({ "id": "q2" })),
        )
        .await,
        404,
        &error_body("not_queued", "Queued prompt not found."),
    );
    let all = entries(&session_path);
    assert!(
        all.iter()
            .any(|entry| entry["type"] == "queued_prompt_removed"
                && entry["queueId"].as_str() == Some("q1")
                && entry["reason"].as_str() == Some("user")),
        "remove is persisted"
    );
    assert!(
        all.iter()
            .any(|entry| entry["type"] == "queued_prompt_removed"
                && entry["queueId"].as_str() == Some("q2")
                && entry["reason"].as_str() == Some("aborted")),
        "abort is persisted"
    );

    let _ = std::fs::remove_dir_all(&root);
    let _ = session_id;
}
