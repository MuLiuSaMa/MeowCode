//! `/git/commit-message` 纯函数契约（↔ `fixtures/git-message/cases.json`）。
//!
//! 15 条用例由 `scripts/rust-git-message-contract.mjs record` 从 Node 的
//! `dist/agent/commit-message.js` 直接跑出来：`summarizePatch` / `buildUserPrompt` /
//! `cleanCommitMessage` 三条导出，输入输出逐字节。这里逐条回放，比的是一整段文本
//! （不做任何归一化——这些函数没有随机量）。

use std::path::Path;

use meow_git::CommitContext;
use meow_server::commit_message::{build_user_prompt, clean_commit_message, summarize_patch};
use serde::Deserialize;
use serde_json::Value;

#[derive(Deserialize)]
struct CaseTable {
    cases: Vec<Case>,
}

#[derive(Deserialize)]
struct Case {
    name: String,
    kind: String,
    input: Value,
    output: Value,
}

fn context_from(value: &Value) -> CommitContext {
    let subjects = value
        .get("recentSubjects")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    CommitContext {
        recent_subjects: subjects,
        stat_text: value
            .get("statText")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        patch_text: value
            .get("patchText")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
    }
}

#[test]
fn commit_message_helpers_match_the_node_recordings() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../fixtures/git-message/cases.json");
    let text = std::fs::read_to_string(&path).expect("fixture is readable");
    let table: CaseTable = serde_json::from_str(&text).expect("fixture is valid JSON");
    assert!(!table.cases.is_empty(), "fixture has cases");

    let mut failures: Vec<String> = Vec::new();
    for case in &table.cases {
        match case.kind.as_str() {
            "summarizePatch" => {
                let input = case.input.as_str().unwrap_or_default();
                let actual = summarize_patch(Some(input));
                let expected = case.output.as_str().unwrap_or_default();
                if actual != expected {
                    failures.push(format!(
                        "{}:\n  expected {expected:?}\n  actual   {actual:?}",
                        case.name
                    ));
                }
            }
            "buildUserPrompt" => {
                let context = context_from(&case.input["context"]);
                let actual = build_user_prompt(&context);
                let expected = case.output.as_str().unwrap_or_default();
                if actual != expected {
                    failures.push(format!(
                        "{}:\n  expected {expected:?}\n  actual   {actual:?}",
                        case.name
                    ));
                }
            }
            "cleanCommitMessage" => {
                let input = case.input.as_str().unwrap_or_default();
                let actual = clean_commit_message(input);
                let expected = match &case.output {
                    Value::Null => None,
                    Value::String(text) => Some(text.clone()),
                    other => panic!("unexpected output shape: {other}"),
                };
                if actual != expected {
                    failures.push(format!(
                        "{}:\n  expected {expected:?}\n  actual   {actual:?}",
                        case.name
                    ));
                }
            }
            other => panic!("unknown case kind {other}"),
        }
    }

    assert!(
        failures.is_empty(),
        "commit-message contract drifted ({} case(s)):\n{}",
        failures.len(),
        failures.join("\n\n")
    );
}

// ---------------------------------------------------------------------------
// 路由的校验分支（不触发模型调用）
// ---------------------------------------------------------------------------

mod route {
    use axum::body::Body;
    use axum::http::{Request, StatusCode, header};
    use http_body_util::BodyExt;
    use meow_server::config::Config;
    use meow_server::{App, build};
    use tower::ServiceExt;

    const TOKEN: &str = "commit-message-test";

    fn app() -> (App, std::path::PathBuf) {
        let root = std::env::temp_dir().join(format!(
            "meow-commit-message-{}-{}",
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
        let response = app
            .router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/git/commit-message")
                    .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body.to_owned()))
                    .unwrap(),
            )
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
    async fn a_non_string_hint_is_a_bad_request() {
        let (app, root) = app();
        let (status, body) = post(&app, r#"{"hint":42}"#).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            body,
            r#"{"error":{"code":"invalid_request","message":"hint must be a string."}}"#
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn without_an_active_session_there_is_nothing_to_commit() {
        let (app, root) = app();
        let (status, body) = post(&app, "{}").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(
            body,
            r#"{"error":{"code":"no_session","message":"No active session."}}"#
        );
        let _ = std::fs::remove_dir_all(root);
    }
}
