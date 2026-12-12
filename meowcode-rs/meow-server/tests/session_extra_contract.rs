//! `session_extra_contract`：S16 五条路由的端到端契约。
//!
//! 事实来源是 `D:/MeowCode/src/server/server.ts` 与它调用的 `src/agent/session-store.ts` /
//! `src/agent/session-derive.ts`。期望值由**手工逐字段对照 Node 源码**得到（没有现成的 Node
//! 录制脚本），关键字段的口径写在每个断言旁。
//!
//! 覆盖：
//! - `GET /session`：整段响应体的键序与取值（磁盘可还原部分逐字节比较；纯内存字段按空闲语义）。
//! - `GET /workspace/files`：无 ripgrep 时的错误码（环境相关，只断言 code）。
//! - `POST /session/compact`：无会话 / 无未压缩消息两条 400。
//! - `POST /session/checkpoints/restore`：派生文件的 header、截断、标题条目与 state.json 指针。
//! - `POST /provider/models`：`baseUrl is required.`（不触网）。
//!
//! 运行前主线程需要把 4 个 `mod` 注册进 `meow-server/src/lib.rs`（见 handoff-SID.md）。

use std::path::{Path, PathBuf};

use axum::Router;
use axum::body::Body;
use axum::http::Request;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

fn temp_root(name: &str) -> PathBuf {
    let root =
        std::env::temp_dir().join(format!("meow-session-extra-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("sessions")).unwrap();
    std::fs::create_dir_all(root.join("workspace")).unwrap();
    root
}

fn app_for(root: &Path) -> Router {
    let state = meow_server::AppState {
        inner: std::sync::Arc::new(meow_server::AppInner {
            token: "contract-token".to_owned(),
            version: "1.7.0".to_owned(),
            catalog: std::sync::Arc::new(meow_store::SessionCatalog::new(root.join("sessions"))),
            events: std::sync::Arc::new(meow_server::events::EventHub::new()),
            workspace: root.join("workspace"),
            home_dir: root.to_path_buf(),
            diagnostics: std::sync::Arc::new(meow_core::diagnostics::TraceRing::new()),
        }),
    };
    meow_server::routes_session_extra::router(state.clone()).with_state(state)
}

fn write_session(root: &Path, entries: &[Value]) -> PathBuf {
    let path = root.join("sessions").join("sess-extra.jsonl");
    let lines: Vec<String> = entries.iter().map(|entry| entry.to_string()).collect();
    std::fs::write(&path, format!("{}\n", lines.join("\n"))).unwrap();
    std::fs::write(
        root.join("sessions").join("state.json"),
        json!({ "version": 1, "lastSessionFile": path.to_string_lossy() }).to_string(),
    )
    .unwrap();
    path
}

async fn call(app: Router, method: &str, uri: &str, body: Option<Value>) -> (u16, String) {
    let mut request = Request::builder().method(method).uri(uri);
    let body = match body {
        Some(value) => {
            request = request.header("content-type", "application/json");
            Body::from(serde_json::to_vec(&value).unwrap())
        }
        None => Body::empty(),
    };
    let response = app.oneshot(request.body(body).unwrap()).await.unwrap();
    let status = response.status().as_u16();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

fn quoted(text: &str) -> String {
    serde_json::to_string(text).unwrap()
}

fn session_fixture(cwd: &str) -> Vec<Value> {
    vec![
        json!({
            "type": "session",
            "version": 2,
            "id": "sess-extra",
            "cwd": cwd,
            "createdAt": "2026-01-01T00:00:00.000Z",
            "worktree": { "branch": "feat" }
        }),
        json!({ "type": "message", "id": "m1", "parentId": "s", "timestamp": "2026-01-01T00:00:00.000Z", "message": { "role": "user", "content": "hi" } }),
        json!({ "type": "title", "id": "t1", "parentId": null, "timestamp": "2026-01-01T00:00:00.000Z", "title": "Demo" }),
        // 同一 roundId 的第二条覆盖第一条（Node 的 Map.set 保位语义）
        json!({ "type": "usage", "roundId": "r1", "inputTokens": 100, "outputTokens": 20, "cacheReadTokens": 40, "source": "chat" }),
        json!({ "type": "usage", "roundId": "r1", "inputTokens": 150, "outputTokens": 30, "source": "chat" }),
        // 旁路调用不累计
        json!({ "type": "usage", "roundId": "r2", "inputTokens": 999, "outputTokens": 999, "source": "title" }),
        json!({ "type": "metrics", "tokensPerSecond": 12.5, "responseMs": 340, "firstTokenMs": 120 }),
        json!({ "type": "plan", "steps": [ { "step": "one" } ], "explanation": "why" }),
        json!({ "type": "session_settings", "approvalMode": "default", "mode": "plan", "agentProfile": "minimal", "harnessArchitecture": "custom-x" }),
        json!({ "type": "subagent", "agentId": "a1", "callId": "c1", "description": "d", "status": "running", "startedAt": "2026-01-01T00:00:01.000Z", "usage": { "inputTokens": 1 } }),
        json!({ "type": "subagent", "agentId": "a1", "callId": "c1", "description": "d2", "agentType": "general", "background": true, "status": "completed", "startedAt": "2026-01-01T00:00:01.000Z", "endedAt": "2026-01-01T00:00:02.000Z", "durationMs": 5 }),
        json!({ "type": "message", "id": "m2", "parentId": "m1", "timestamp": "2026-01-01T00:00:02.000Z", "message": { "role": "assistant", "content": "hello" } }),
        json!({ "type": "checkpoint", "id": "cp-one", "timestamp": "2026-01-01T00:00:03.000Z", "label": "cp-one", "auto": false, "fileChanges": [] }),
        json!({ "type": "compaction_summary", "summary": "S1", "keepRecentMessages": 0 }),
        json!({ "type": "message", "id": "m3", "parentId": "m2", "timestamp": "2026-01-01T00:00:04.000Z", "message": { "role": "user", "content": "after" } }),
    ]
}

#[tokio::test]
async fn session_extra_routes_match_the_node_contract() {
    let root = temp_root("main");
    let cwd = root.join("workspace");
    let file = write_session(&root, &session_fixture(&cwd.to_string_lossy()));
    let app = app_for(&root);

    // ---- GET /session：整段响应体（键序 = Node 对象字面量顺序） ----
    let (status, body) = call(app.clone(), "GET", "/session", None).await;
    assert_eq!(status, 200, "GET /session status");
    let expected = format!(
        concat!(
            r#"{{"id":"sess-extra","cwd":{},"worktree":{{"branch":"feat"}},"filePath":{},"#,
            r#""createdAt":"2026-01-01T00:00:00.000Z","messageCount":3,"title":"Demo","#,
            r#""plan":{{"steps":[{{"step":"one"}}],"explanation":"why"}},"compactionSummary":"S1","#,
            r#""running":false,"runningSessionId":null,"runningSessionIds":[],"pendingApproval":null,"#,
            r#""pendingApprovals":[],"pendingAsk":null,"queuedPrompts":[],"recoveredPrompts":[],"#,
            r#""approvalMode":"ask","mode":"plan","agentProfile":"minimal","harnessArchitecture":"custom-x","#,
            r#""lastTurn":null,"compactingSessionIds":[],"lastError":null,"#,
            r#""usage":{{"inputTokens":150,"uncachedInputTokens":0,"outputTokens":30,"cacheReadTokens":0,"#,
            r#""cacheWriteTokens":0,"cacheInputTokens":0,"cacheReported":false,"hasUsage":true}},"#,
            r#""metrics":{{"tokensPerSecond":12.5,"responseMs":340,"firstTokenMs":120}},"#,
            r#""subagents":[{{"agentId":"a1","parentSessionId":"sess-extra","callId":"c1","description":"d2","#,
            r#""agentType":"general","background":true,"status":"completed","startedAt":"2026-01-01T00:00:01.000Z","#,
            r#""endedAt":"2026-01-01T00:00:02.000Z","durationMs":5}}]}}"#
        ),
        quoted(&cwd.to_string_lossy()),
        quoted(&file.to_string_lossy()),
    );
    assert_eq!(body, expected, "GET /session body");

    // ---- GET /workspace/files：ripgrep 缺失 → 500 list_failed ----
    unsafe {
        std::env::set_var(
            "MEOWCODE_RIPGREP_PATH",
            root.join("no-such-rg").to_string_lossy().into_owned(),
        );
    }
    let (status, body) = call(app.clone(), "GET", "/workspace/files", None).await;
    unsafe {
        std::env::remove_var("MEOWCODE_RIPGREP_PATH");
    }
    assert_eq!(status, 500, "GET /workspace/files status");
    let parsed: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(parsed["error"]["code"], "list_failed");

    // ---- POST /session/compact：有未压缩消息时会走到 provider，这里只测确定性前置 ----
    let empty_root = temp_root("compact");
    write_session(
        &empty_root,
        &[
            json!({ "type": "session", "version": 2, "id": "s", "cwd": empty_root.join("workspace").to_string_lossy(), "createdAt": "2026-01-01T00:00:00.000Z" }),
            json!({ "type": "message", "id": "m1", "parentId": "s", "timestamp": "2026-01-01T00:00:00.000Z", "message": { "role": "user", "content": "hi" } }),
            json!({ "type": "compaction_summary", "summary": "S1", "keepRecentMessages": 0 }),
        ],
    );
    let (status, body) = call(app_for(&empty_root), "POST", "/session/compact", None).await;
    assert_eq!(status, 400, "compact nothing-to-do status");
    assert_eq!(
        body,
        r#"{"error":{"code":"invalid_request","message":"Nothing to compact yet."}}"#
    );

    let bare_root = temp_root("bare");
    let (status, body) = call(app_for(&bare_root), "POST", "/session/compact", None).await;
    assert_eq!(status, 400, "compact without a session status");
    assert_eq!(
        body,
        r#"{"error":{"code":"invalid_request","message":"No active session. Create a session first."}}"#
    );

    // ---- POST /session/checkpoints/restore ----
    let restore_app = app.clone();
    let (status, body) = call(
        restore_app.clone(),
        "POST",
        "/session/checkpoints/restore",
        Some(json!({})),
    )
    .await;
    assert_eq!(status, 400, "restore without checkpointId");
    assert_eq!(
        body,
        r#"{"error":{"code":"invalid_request","message":"checkpointId is required."}}"#
    );

    let (status, body) = call(
        restore_app.clone(),
        "POST",
        "/session/checkpoints/restore",
        Some(json!({ "checkpointId": "nope" })),
    )
    .await;
    assert_eq!(status, 404, "restore unknown checkpoint");
    assert_eq!(
        body,
        r#"{"error":{"code":"checkpoint_not_found","message":"Checkpoint not found in this session."}}"#
    );

    let outside = root.join("workspace").join("evil.jsonl");
    let (status, body) = call(
        restore_app.clone(),
        "POST",
        "/session/checkpoints/restore",
        Some(json!({ "checkpointId": "cp-one", "filePath": outside.to_string_lossy() })),
    )
    .await;
    assert_eq!(status, 400, "restore outside sessions dir");
    assert_eq!(
        body,
        r#"{"error":{"code":"invalid_request","message":"No session to restore from."}}"#
    );

    let (status, body) = call(
        restore_app,
        "POST",
        "/session/checkpoints/restore",
        Some(json!({ "checkpointId": "cp-one" })),
    )
    .await;
    assert_eq!(status, 200, "restore status");
    let restored: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(restored["cwd"], cwd.to_string_lossy().as_ref());
    assert_eq!(
        restored["title"], "Demo（检查点：cp-one）",
        "title suffix follows session-derive.ts:198-204"
    );
    let derived_path = PathBuf::from(restored["filePath"].as_str().unwrap());
    assert!(derived_path.exists(), "derived session file exists");
    assert_eq!(
        restored["id"].as_str().unwrap().len(),
        36,
        "randomUUID() shape"
    );

    // state.json 指针切到派生会话（rememberActiveSession）
    let state_text = std::fs::read_to_string(root.join("sessions").join("state.json")).unwrap();
    let state: Value = serde_json::from_str(&state_text).unwrap();
    assert_eq!(
        state["lastSessionFile"].as_str().unwrap(),
        derived_path.to_string_lossy().as_ref()
    );

    // 派生文件：header 血缘 + 截断 + 不带检查点/子 Agent
    let content = std::fs::read_to_string(&derived_path).unwrap();
    let lines: Vec<Value> = content
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let header = &lines[0];
    assert_eq!(header["type"], "session");
    assert_eq!(header["version"], 2);
    assert_eq!(header["id"], restored["id"]);
    assert_eq!(header["cwd"], cwd.to_string_lossy().as_ref());
    assert_eq!(header["parentSessionId"], "sess-extra");
    assert_eq!(header["rootSessionId"], "sess-extra");
    assert_eq!(header["snapshotOwnerId"], "sess-extra");
    assert_eq!(header["worktree"], json!({ "branch": "feat" }));
    assert!(
        !lines.iter().any(|entry| entry["type"] == "subagent"),
        "subagent entries are dropped (session-derive.ts:100-106)"
    );
    assert!(
        !lines
            .iter()
            .any(|entry| entry["type"] == "checkpoint" && entry["id"] == "cp-one"),
        "the cut checkpoint is not copied"
    );
    assert!(
        !lines
            .iter()
            .any(|entry| entry["type"] == "compaction_summary"),
        "entries after the checkpoint are truncated"
    );
    let last = lines.last().unwrap();
    assert_eq!(last["type"], "title");
    assert_eq!(last["parentId"], Value::Null);
    assert_eq!(last["title"], "Demo（检查点：cp-one）");

    // ---- POST /provider/models ----
    let (status, body) = call(
        app_for(&bare_root),
        "POST",
        "/provider/models",
        Some(json!({})),
    )
    .await;
    assert_eq!(status, 400, "provider models without baseUrl");
    assert_eq!(
        body,
        r#"{"error":{"code":"invalid_request","message":"baseUrl is required."}}"#
    );

    // ---- 无会话时 GET /session 的 404 ----
    let (status, body) = call(app_for(&bare_root), "GET", "/session", None).await;
    assert_eq!(status, 404);
    assert_eq!(
        body,
        r#"{"error":{"code":"no_session","message":"No active session."}}"#
    );

    let _ = std::fs::remove_dir_all(&root);
    let _ = std::fs::remove_dir_all(&empty_root);
    let _ = std::fs::remove_dir_all(&bare_root);
}
