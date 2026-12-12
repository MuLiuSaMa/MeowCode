//! `POST /sessions/delete` 与 `POST /sessions/branch` 的契约测试
//! （↔ `src/server/server.ts:2122-2216` / `:2217-2335`）。
//!
//! 每个用例从一份全新的临时树开始，直接铺会话文件 / `state.json` / `assets` / `subagents` /
//! `.partial` / `.search`，再用与 `lib.rs::build` 同构的 Router（鉴权 + 404 兜底 + 本模块）发请求。
//! 断言分三层：
//!
//! 1. **响应体原文**：键序是契约（`{deleted, activeSessionId}` / `{id, cwd, filePath,
//!    createdAt, title}`），非确定值（uuid / 时间戳 / 文件名）先解析再按位置与形状断言；
//! 2. **请求之后的磁盘树**：删掉的文件 / 目录、新建的会话文件、分支文件逐行内容、`state.json`
//!    指针；
//! 3. **错误体**：`{error:{code,message}}` 与 Node 的 `sendError` 逐字一致。
//!
//! 未覆盖：409 `session_busy`。它要求会话在本进程里有 actor 且队列非空（Node 的
//! `hasPendingWork`），Rust 侧只能靠投递过 prompt 才出现，单测里没有回合线程可起。

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use axum::middleware;
use http_body_util::BodyExt;
use meow_server::{AppInner, AppState, auth, routes, routes_session_manage};
use serde_json::Value;
use tower::ServiceExt;

const TOKEN: &str = "session-manage-test";
static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

fn temp_root(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "meow-session-manage-{name}-{}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or(0),
        NEXT_DIR.fetch_add(1, Ordering::SeqCst)
    ));
    std::fs::create_dir_all(root.join("sessions")).expect("sessions dir");
    std::fs::create_dir_all(root.join("workspace")).expect("workspace dir");
    root
}

/// 与 `lib.rs::build` 同构的 Router：鉴权中间件、404 兜底，外加本模块的两条写路由。
fn app(root: &Path) -> Router {
    let state = AppState {
        inner: Arc::new(AppInner {
            token: TOKEN.to_owned(),
            version: "1.7.0".to_owned(),
            catalog: Arc::new(meow_store::SessionCatalog::new(root.join("sessions"))),
            events: Arc::new(meow_server::events::EventHub::new()),
            workspace: root.join("workspace"),
            home_dir: root.to_path_buf(),
            diagnostics: std::sync::Arc::new(meow_core::diagnostics::TraceRing::new()),
        }),
    };
    Router::new()
        .merge(routes_session_manage::router())
        .fallback(routes::not_found)
        .method_not_allowed_fallback(routes::not_found)
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth::require_token,
        ))
        .with_state(state)
}

async fn post(app: &Router, path: &str, body: Option<&str>) -> (StatusCode, String) {
    let mut builder = Request::builder()
        .method("POST")
        .uri(path)
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"));
    let bytes = match body {
        Some(body) => {
            builder = builder.header(header::CONTENT_TYPE, "application/json");
            body.as_bytes().to_vec()
        }
        None => Vec::new(),
    };
    let response = app
        .clone()
        .oneshot(builder.body(Body::from(bytes)).unwrap())
        .await
        .expect("router responds");
    let status = response.status();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("body collects")
        .to_bytes();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

fn body_with_path(path: &Path) -> String {
    format!(
        r#"{{"filePath":{}}}"#,
        serde_json::to_string(&path.to_string_lossy()).expect("path serializes")
    )
}

fn sessions_dir(root: &Path) -> PathBuf {
    root.join("sessions")
}

fn session_header(id: &str, cwd: &str) -> String {
    // Windows 的 cwd 带反斜杠：交给 serde_json 转义，别手写 JSON
    serde_json::to_string(&serde_json::json!({
        "type": "session",
        "version": 2,
        "id": id,
        "cwd": cwd,
        "createdAt": "2026-01-01T00:00:00.000Z",
    }))
    .expect("header serializes")
}

fn write_session_file(sessions: &Path, name: &str, header: &str, entries: &[&str]) {
    let mut text = String::new();
    text.push_str(header);
    text.push('\n');
    for entry in entries {
        text.push_str(entry);
        text.push('\n');
    }
    std::fs::write(sessions.join(name), text).expect("session file");
}

fn write_state(sessions: &Path, last: &Path) {
    let value = serde_json::json!({
        "version": 1,
        "lastSessionFile": last.to_string_lossy(),
        "updatedAt": "2026-01-01T00:00:00.000Z",
    });
    std::fs::write(
        sessions.join("state.json"),
        serde_json::to_vec(&value).expect("state serializes"),
    )
    .expect("state.json");
}

fn read_state(sessions: &Path) -> Value {
    let text = std::fs::read_to_string(sessions.join("state.json")).expect("state.json exists");
    serde_json::from_str(&text).expect("state.json parses")
}

fn jsonl_names(directory: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(directory)
        .expect("directory exists")
        .filter_map(|entry| {
            let entry = entry.expect("dir entry");
            let name = entry.file_name().to_string_lossy().into_owned();
            name.ends_with(".jsonl").then_some(name)
        })
        .collect();
    names.sort();
    names
}

fn lines_of(path: &Path) -> Vec<Value> {
    let text = std::fs::read_to_string(path).expect("session file readable");
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).expect("each line is JSON"))
        .collect()
}

fn is_uuid(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() == 36
        && bytes.iter().enumerate().all(|(index, byte)| match index {
            8 | 13 | 18 | 23 => *byte == b'-',
            _ => byte.is_ascii_hexdigit(),
        })
}

// ---------------------------------------------------------------------------
// POST /sessions/delete
// ---------------------------------------------------------------------------

#[tokio::test]
async fn delete_requires_a_session_file_inside_the_sessions_directory() {
    let root = temp_root("delete-invalid");
    let app = app(&root);
    let sessions = sessions_dir(&root);

    let (status, body) = post(&app, "/sessions/delete", Some("{}")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        body,
        r#"{"error":{"code":"invalid_request","message":"filePath must be a session file."}}"#
    );

    // 目录外的路径、子目录里的路径、非 .jsonl 都拒绝
    for raw in [
        "../evil.jsonl".to_owned(),
        sessions
            .join("sub")
            .join("x.jsonl")
            .to_string_lossy()
            .into_owned(),
        sessions.join("state.json").to_string_lossy().into_owned(),
        String::new(),
    ] {
        let (status, body) = post(
            &app,
            "/sessions/delete",
            Some(&format!(
                r#"{{"filePath":{}}}"#,
                serde_json::to_string(&raw).unwrap()
            )),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "path {raw:?} must be rejected"
        );
        assert_eq!(
            body,
            r#"{"error":{"code":"invalid_request","message":"filePath must be a session file."}}"#
        );
    }

    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn deleting_a_missing_session_is_a_successful_noop() {
    let root = temp_root("delete-missing");
    let app = app(&root);
    let sessions = sessions_dir(&root);

    let missing = sessions.join("missing.jsonl");
    let (status, body) = post(&app, "/sessions/delete", Some(&body_with_path(&missing))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, r#"{"deleted":true}"#);
    // ENOENT 被吞掉：不会顺手开新会话
    assert!(jsonl_names(&sessions).is_empty());
    assert!(!sessions.join("state.json").exists());

    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn deleting_the_current_session_opens_a_fresh_one_in_the_same_cwd() {
    let root = temp_root("delete-current");
    let app = app(&root);
    let sessions = sessions_dir(&root);

    // 会话 id 取 UUID 形状：`subagents/<父id>/` 的清理只对这个形状生效
    let id = "11111111-1111-4111-8111-111111111111";
    // cwd 用真实绝对路径：删除当前会话时 `newSession` 会先 path.resolve(cwd) 再建新会话
    let cwd = root.join("project").to_string_lossy().into_owned();
    write_session_file(
        &sessions,
        "current.jsonl",
        &session_header(id, &cwd),
        &[
            r#"{"type":"message","id":"m1","parentId":null,"timestamp":"t","message":{"role":"user","content":"hi"}}"#,
        ],
    );
    std::fs::create_dir_all(sessions.join("assets").join(id)).unwrap();
    std::fs::write(sessions.join("assets").join(id).join("img-0.png"), b"png").unwrap();
    std::fs::create_dir_all(sessions.join("subagents").join(id)).unwrap();
    std::fs::write(
        sessions.join("subagents").join(id).join("transcript.jsonl"),
        b"{}\n",
    )
    .unwrap();
    std::fs::create_dir_all(sessions.join(".partial")).unwrap();
    std::fs::write(sessions.join(".partial").join(format!("{id}.json")), b"{}").unwrap();
    std::fs::create_dir_all(sessions.join(".search")).unwrap();
    std::fs::write(sessions.join(".search").join("current.jsonl.json"), b"{}").unwrap();
    write_state(&sessions, &sessions.join("current.jsonl"));

    let (status, body) = post(
        &app,
        "/sessions/delete",
        Some(&body_with_path(&sessions.join("current.jsonl"))),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    // 键序 + 键数：`{ deleted, activeSessionId }`
    assert!(
        body.starts_with(r#"{"deleted":true,"activeSessionId":""#),
        "{body}"
    );
    let value: Value = serde_json::from_str(&body).expect("json body");
    assert_eq!(value.as_object().map(|object| object.len()), Some(2));
    assert_eq!(value["deleted"], Value::Bool(true));
    let active = value["activeSessionId"]
        .as_str()
        .expect("activeSessionId is a string")
        .to_owned();
    assert!(is_uuid(&active), "{active}");

    // 源文件与它的一整套旁路产物都清掉了
    assert!(!sessions.join("current.jsonl").exists());
    assert!(!sessions.join("assets").join(id).exists());
    assert!(!sessions.join("subagents").join(id).exists());
    assert!(
        !sessions
            .join(".partial")
            .join(format!("{id}.json"))
            .exists()
    );
    assert!(!sessions.join(".search").join("current.jsonl.json").exists());

    // 新会话：同一个 cwd、只有头部、id 就是响应里的 activeSessionId
    let names = jsonl_names(&sessions);
    assert_eq!(names.len(), 1, "{names:?}");
    let new_path = sessions.join(&names[0]);
    let lines = lines_of(&new_path);
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0]["type"], Value::from("session"));
    assert_eq!(lines[0]["id"], Value::from(active.as_str()));
    assert_eq!(lines[0]["cwd"], Value::from(cwd.as_str()));
    assert_eq!(lines[0]["version"], Value::from(2));

    // state.json 已经指向新文件
    assert_eq!(
        read_state(&sessions)["lastSessionFile"],
        Value::from(new_path.to_string_lossy().into_owned())
    );

    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn deleting_a_background_session_keeps_the_active_pointer() {
    let root = temp_root("delete-background");
    let app = app(&root);
    let sessions = sessions_dir(&root);

    write_session_file(
        &sessions,
        "active.jsonl",
        &session_header("sess-active", "/work/proj"),
        &[],
    );
    write_session_file(
        &sessions,
        "background.jsonl",
        &session_header("sess-background", "/work/other"),
        &[],
    );
    write_state(&sessions, &sessions.join("active.jsonl"));

    let (status, body) = post(
        &app,
        "/sessions/delete",
        Some(&body_with_path(&sessions.join("background.jsonl"))),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    // 不是当前会话：响应里没有 activeSessionId，也不会新建会话
    assert_eq!(body, r#"{"deleted":true}"#);
    assert_eq!(jsonl_names(&sessions), vec!["active.jsonl".to_owned()]);
    assert_eq!(
        read_state(&sessions)["lastSessionFile"],
        Value::from(sessions.join("active.jsonl").to_string_lossy().into_owned())
    );

    let _ = std::fs::remove_dir_all(root);
}

// ---------------------------------------------------------------------------
// POST /sessions/branch
// ---------------------------------------------------------------------------

#[tokio::test]
async fn branch_requires_a_session_file() {
    let root = temp_root("branch-invalid");
    let app = app(&root);

    let (status, body) = post(&app, "/sessions/branch", Some("{}")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        body,
        r#"{"error":{"code":"invalid_request","message":"filePath must be a session file."}}"#
    );

    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn branching_copies_assets_rewrites_refs_and_activates_the_branch() {
    let root = temp_root("branch-assets");
    let app = app(&root);
    let sessions = sessions_dir(&root);

    let source_header = r#"{"type":"session","version":2,"id":"sess-a","cwd":"/work/proj","createdAt":"2026-01-01T00:00:00.000Z","rootSessionId":"root-1","worktree":{"base":"main","branch":"feat"}}"#;
    write_session_file(
        &sessions,
        "source.jsonl",
        source_header,
        &[
            r#"{"type":"message","id":"m1","parentId":null,"timestamp":"t","message":{"role":"user","content":"look"},"imageRefs":[{"file":"sess-a/img-0.png","mimeType":"image/png","name":"p.png"}]}"#,
            r#"{"type":"subagent","agentId":"agent-1","status":"completed"}"#,
            r#"{"type":"queued_prompt","id":"q1","queueId":"q1","text":"next"}"#,
            r#"{"type":"title","id":"t1","parentId":null,"timestamp":"t","title":"Hello"}"#,
        ],
    );
    std::fs::create_dir_all(sessions.join("assets").join("sess-a")).unwrap();
    std::fs::write(
        sessions.join("assets").join("sess-a").join("img-0.png"),
        b"png-a",
    )
    .unwrap();
    write_state(&sessions, &sessions.join("source.jsonl"));

    let (status, body) = post(
        &app,
        "/sessions/branch",
        Some(&body_with_path(&sessions.join("source.jsonl"))),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // 键序：id, cwd, filePath, createdAt, title
    assert!(body.starts_with(r#"{"id":""#), "{body}");
    assert!(
        body.contains(r#"","cwd":"/work/proj","filePath":"#),
        "{body}"
    );
    assert!(body.contains(r#"","createdAt":"#), "{body}");
    assert!(body.ends_with(r#"","title":"Hello（分支）"}"#), "{body}");
    let value: Value = serde_json::from_str(&body).expect("json body");
    assert_eq!(value.as_object().map(|object| object.len()), Some(5));
    let branch_id = value["id"].as_str().expect("id").to_owned();
    assert!(is_uuid(&branch_id), "{branch_id}");
    let created_at = value["createdAt"].as_str().expect("createdAt");
    assert!(
        created_at.ends_with('Z') && created_at.len() == 24,
        "{created_at}"
    );
    let branch_path = PathBuf::from(value["filePath"].as_str().expect("filePath"));
    assert_eq!(branch_path, sessions.join(branch_path.file_name().unwrap()));
    assert_ne!(branch_path, sessions.join("source.jsonl"));

    // 分支文件：新头 + 复制条目（无 subagent；源的 title 照抄）+ 追加的分支标题
    let lines = lines_of(&branch_path);
    assert_eq!(lines.len(), 5, "{lines:?}");
    assert_eq!(lines[0]["type"], Value::from("session"));
    assert_eq!(lines[0]["version"], Value::from(2));
    assert_eq!(lines[0]["id"], Value::from(branch_id.as_str()));
    assert_eq!(lines[0]["cwd"], Value::from("/work/proj"));
    assert_eq!(lines[0]["parentSessionId"], Value::from("sess-a"));
    assert_eq!(lines[0]["rootSessionId"], Value::from("root-1"));
    assert_eq!(lines[0]["worktree"]["base"], Value::from("main"));
    assert_eq!(
        lines[1]["imageRefs"][0]["file"],
        Value::from(format!("{branch_id}/img-0.png").as_str())
    );
    assert_eq!(
        lines[1]["imageRefs"][0]["mimeType"],
        Value::from("image/png")
    );
    assert_eq!(lines[1]["imageRefs"][0]["name"], Value::from("p.png"));
    // hydrateImages：资产读回 message.images（base64），引用同时保留
    assert_eq!(
        lines[1]["message"]["images"][0]["data"],
        Value::from("cG5nLWE=")
    );
    assert_eq!(
        lines[1]["message"]["images"][0]["mimeType"],
        Value::from("image/png")
    );
    assert_eq!(
        lines[1]["message"]["images"][0]["name"],
        Value::from("p.png")
    );
    // 源文件没有被 hydrate 改写
    assert!(
        !std::fs::read_to_string(sessions.join("source.jsonl"))
            .unwrap()
            .contains("\"images\"")
    );
    // 排队消息照抄
    assert_eq!(lines[2]["type"], Value::from("queued_prompt"));
    assert_eq!(lines[2]["text"], Value::from("next"));
    assert_eq!(lines[3]["type"], Value::from("title"));
    assert_eq!(lines[3]["title"], Value::from("Hello"));
    assert_eq!(lines[4]["type"], Value::from("title"));
    assert_eq!(lines[4]["parentId"], Value::Null);
    assert_eq!(lines[4]["title"], Value::from("Hello（分支）"));
    assert!(
        !std::fs::read_to_string(&branch_path)
            .unwrap()
            .contains("\"type\":\"subagent\"")
    );

    // assets 拷到分支名下，源目录保留
    assert_eq!(
        std::fs::read(sessions.join("assets").join(&branch_id).join("img-0.png")).unwrap(),
        b"png-a"
    );
    assert_eq!(
        std::fs::read(sessions.join("assets").join("sess-a").join("img-0.png")).unwrap(),
        b"png-a"
    );

    // state.json 指向分支
    assert_eq!(
        read_state(&sessions)["lastSessionFile"],
        Value::from(branch_path.to_string_lossy().into_owned())
    );

    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn branching_without_assets_keeps_the_original_refs() {
    let root = temp_root("branch-no-assets");
    let app = app(&root);
    let sessions = sessions_dir(&root);

    write_session_file(
        &sessions,
        "source.jsonl",
        &session_header("sess-a", "/work/proj"),
        &[
            r#"{"type":"message","id":"m1","parentId":null,"timestamp":"t","message":{"role":"user","content":"look"},"imageRefs":[{"file":"sess-a/img-0.png","mimeType":"image/png"}]}"#,
            // 结尾不是 user 消息：避免 switchSession 的 dangling-user 恢复在分支文件里追加条目
            r#"{"type":"turn_end","id":"e1","parentId":"m1","timestamp":"t","turnId":"turn-1","status":"completed"}"#,
        ],
    );

    let (status, body) = post(
        &app,
        "/sessions/branch",
        Some(&body_with_path(&sessions.join("source.jsonl"))),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let value: Value = serde_json::from_str(&body).expect("json body");
    let branch_id = value["id"].as_str().expect("id").to_owned();
    let branch_path = PathBuf::from(value["filePath"].as_str().expect("filePath"));

    // 源会话没有 assets 目录（ENOENT 属常态）：引用照抄，不建分支 assets 目录
    let lines = lines_of(&branch_path);
    assert_eq!(
        lines[1]["imageRefs"][0]["file"],
        Value::from("sess-a/img-0.png")
    );
    // 资产读不到时 hydrate 静默跳过：message 里没有 images
    assert!(lines[1]["message"].get("images").is_none());
    assert!(!sessions.join("assets").join(&branch_id).exists());
    // 没有标题：响应里是 null，文件里也没有 title 行
    assert_eq!(value["title"], Value::Null);
    assert_eq!(lines.len(), 3);
    assert_eq!(lines[2]["type"], Value::from("turn_end"));

    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn branching_closes_a_dangling_user_message_like_switch_session_would() {
    let root = temp_root("branch-recovery");
    let app = app(&root);
    let sessions = sessions_dir(&root);

    // 旧写入顺序在 user 消息之后崩溃：Node 的 switchSession 会补 turn_end(interrupted) + recovery
    write_session_file(
        &sessions,
        "source.jsonl",
        &session_header("sess-a", "/work/proj"),
        &[
            r#"{"type":"message","id":"m1","parentId":null,"timestamp":"t","message":{"role":"user","content":"look"}}"#,
        ],
    );

    let (status, body) = post(
        &app,
        "/sessions/branch",
        Some(&body_with_path(&sessions.join("source.jsonl"))),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let value: Value = serde_json::from_str(&body).expect("json body");
    let branch_path = PathBuf::from(value["filePath"].as_str().expect("filePath"));

    let lines = lines_of(&branch_path);
    assert_eq!(lines.len(), 4, "{lines:?}");
    assert_eq!(lines[2]["type"], Value::from("turn_end"));
    assert_eq!(lines[2]["status"], Value::from("interrupted"));
    assert_eq!(
        lines[2]["error"],
        Value::from("The app was restarted before this turn started.")
    );
    let turn_id = lines[2]["turnId"].as_str().expect("turnId");
    assert!(
        turn_id.starts_with("recovered-") && turn_id.len() == 18,
        "{turn_id}"
    );
    assert_eq!(lines[3]["type"], Value::from("recovery"));
    assert_eq!(
        lines[3]["actions"],
        serde_json::json!(["closed dangling user message"])
    );

    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn branching_a_missing_session_reports_branch_failed() {
    let root = temp_root("branch-missing");
    let app = app(&root);
    let sessions = sessions_dir(&root);

    let missing = sessions.join("missing.jsonl");
    let (status, body) = post(&app, "/sessions/branch", Some(&body_with_path(&missing))).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    let value: Value = serde_json::from_str(&body).expect("json body");
    assert_eq!(value["error"]["code"], Value::from("branch_failed"));
    let message = value["error"]["message"].as_str().expect("message");
    assert!(
        message.starts_with("ENOENT: no such file or directory, open '"),
        "{message}"
    );
    assert!(message.contains("missing.jsonl"), "{message}");
    assert!(jsonl_names(&sessions).is_empty());

    let _ = std::fs::remove_dir_all(root);
}
