//! `/approval/response` 路由与挂起审批的契约（↔ `src/server/server.ts:3384-3414`）。
//!
//! Node 的行为：
//! ```text
//! POST /approval/response { callId, approved, feedback?, remember? }
//!   → 200 { success: true, handled }
//! ```
//! `handled` 由「这个 callId 是否在某个 runtime 的 pendingApprovals 里」决定；Rust 只有一张
//! 进程级挂起表，所以等价于「表里有这个 callId」。结算后等待中的回合拿到决定继续跑。
//!
//! 这里不录 Node fixture：响应体只有两个布尔字段，键序固定（`success` 在前），语义在
//! `turn.rs` 的审批往返契约（`fixtures/turn/approval.json`）里已经钉住。

use std::path::PathBuf;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use meow_core::approval::ApprovalDecision;
use meow_server::config::Config;
use meow_server::{App, build};
use tower::ServiceExt;

const TOKEN: &str = "approval-test";

fn app() -> (App, PathBuf) {
    let root = std::env::temp_dir().join(format!(
        "meow-approval-route-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::create_dir_all(root.join("sessions")).expect("sessions dir");
    std::fs::create_dir_all(root.join("workspace")).expect("workspace dir");
    let app = build(&Config {
        token: TOKEN.to_owned(),
        port: 0,
        sessions_dir: root.join("sessions"),
        version: "1.7.0".to_owned(),
        workspace: root.join("workspace"),
        home_dir: root.clone(),
    });
    (app, root)
}

async fn post(app: &App, body: &str) -> (StatusCode, String) {
    post_with_token(app, body, true).await
}

async fn post_with_token(app: &App, body: &str, authorized: bool) -> (StatusCode, String) {
    let mut builder = Request::builder()
        .method("POST")
        .uri("/approval/response")
        .header(header::CONTENT_TYPE, "application/json");
    if authorized {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {TOKEN}"));
    }
    let response = app
        .router
        .clone()
        .oneshot(builder.body(Body::from(body.to_owned())).unwrap())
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

#[tokio::test]
async fn a_pending_call_is_resolved_and_reported_as_handled() {
    let (app, root) = app();
    let receiver = app.state.approvals().register("call-1");

    let (status, body) = post(
        &app,
        r#"{"callId":"call-1","approved":true,"feedback":"ok"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, r#"{"success":true,"handled":true}"#);
    assert_eq!(
        receiver.recv().expect("decision delivered"),
        ApprovalDecision::Approved
    );
    assert_eq!(app.state.approvals().pending(), 0);

    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn a_denial_carries_the_trimmed_feedback() {
    let (app, root) = app();
    let receiver = app.state.approvals().register("call-2");

    let (status, body) = post(
        &app,
        r#"{"callId":"call-2","approved":false,"feedback":"  no thanks  "}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, r#"{"success":true,"handled":true}"#);
    assert_eq!(
        receiver.recv().expect("decision delivered"),
        ApprovalDecision::Denied {
            feedback: Some("no thanks".to_owned())
        }
    );

    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn an_unknown_call_reports_not_handled() {
    let (app, root) = app();
    let (status, body) = post(&app, r#"{"callId":"missing","approved":true}"#).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, r#"{"success":true,"handled":false}"#);
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn a_missing_call_id_is_a_bad_request() {
    let (app, root) = app();
    let (status, body) = post(&app, r#"{"approved":true}"#).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body.contains("callId is required"), "body: {body}");
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn the_route_requires_the_bearer_token() {
    let (app, root) = app();
    let (status, _) = post_with_token(&app, r#"{"callId":"x","approved":true}"#, false).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let _ = std::fs::remove_dir_all(root);
}
