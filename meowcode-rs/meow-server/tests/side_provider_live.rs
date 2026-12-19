//! 侧边会话的 provider 必须实时跟随 `PUT /config/providers`，并保存/恢复自己的选择。

use std::path::{Path, PathBuf};

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use http_body_util::BodyExt;
use meow_server::config::Config;
use serde_json::{Value, json};
use tower::ServiceExt;

const TOKEN: &str = "side-provider-live-token";

fn provider(id: &str, model: &str) -> Value {
    json!({
        "id": id,
        "name": id,
        "protocol": "openai-chat-completions",
        "baseUrl": "http://127.0.0.1:9/v1",
        "apiKey": "k",
        "model": model,
        "contextWindow": 128000,
        "maxTokens": 4096,
    })
}

fn temp_root() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("meow-side-provider-live-{}", std::process::id()));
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

async fn request(
    app: &meow_server::App,
    method: Method,
    path: &str,
    body: Option<&Value>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"));
    let body = match body {
        Some(body) => {
            builder = builder.header(header::CONTENT_TYPE, "application/json");
            Body::from(body.to_string())
        }
        None => Body::empty(),
    };
    let response = app
        .router
        .clone()
        .oneshot(builder.body(body).expect("build request"))
        .await
        .expect("router");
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

#[tokio::test]
async fn side_session_tracks_live_provider_updates_and_never_falls_back() {
    let root = temp_root();
    let workspace = root.join("workspace");
    unsafe {
        std::env::set_var(
            "MEOWCODE_PROVIDERS",
            Value::Array(vec![provider("p1", "m1")]).to_string(),
        );
        std::env::set_var("MEOWCODE_PROVIDER_ID", "p1");
        std::env::remove_var("MEOWCODE_MAGPIE_FILE");
        std::env::remove_var("MEOWCODE_PROVIDER_PREFS");
    }
    let app = app(&root);

    let (status, created) = request(
        &app,
        Method::POST,
        "/side/session/new",
        Some(&json!({
            "cwd": workspace.to_str().expect("workspace is UTF-8"),
            "providerId": "p1",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "new side session: {created}");

    // 设置页热更新：不重启、不重建侧边 runtime，新 provider 立即可选。
    let (status, body) = request(
        &app,
        Method::PUT,
        "/config/providers",
        Some(&json!({
            "providers": [provider("p1", "m1"), provider("p2", "m2")],
            "providerId": "p1",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "hot update: {body}");
    let (status, body) = request(
        &app,
        Method::PUT,
        "/side/session/model",
        Some(&json!({ "provider": "p2" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "select new provider: {body}");
    let (status, current) = request(&app, Method::GET, "/side/session", None).await;
    assert_eq!(status, StatusCode::OK, "side session: {current}");
    assert_eq!(current["providerId"], "p2", "side selection is remembered");
    let file_path = created["filePath"]
        .as_str()
        .expect("created side file path");
    let persisted = std::fs::read_to_string(file_path).expect("read side session file");
    assert!(
        persisted.lines().any(|line| {
            line.contains("\"type\":\"session_settings\"") && line.contains("\"providerId\":\"p2\"")
        }),
        "side provider selection must be persisted for reopen:\n{persisted}"
    );

    // 删掉当前 provider：不静默回落到 p1；下一条消息得到可读的“模型失效”错误。
    let (status, body) = request(
        &app,
        Method::PUT,
        "/config/providers",
        Some(&json!({
            "providers": [provider("p1", "m1")],
            "providerId": "p1",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "remove provider: {body}");
    let (_, current) = request(&app, Method::GET, "/side/session", None).await;
    assert_eq!(
        current["providerId"], "p2",
        "deleted selection is still reported so the UI can show 未配置"
    );

    let (status, body) = request(
        &app,
        Method::POST,
        "/side/session/prompt",
        Some(&json!({ "message": "hello" })),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "side prompt: {body}");
    let mut last_turn = Value::Null;
    for _ in 0..200 {
        let (_, current) = request(&app, Method::GET, "/side/session", None).await;
        last_turn = current["lastTurn"].clone();
        if last_turn["status"] == "error" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert_eq!(
        last_turn["status"], "error",
        "turn should fail: {last_turn}"
    );
    let message = last_turn["error"].as_str().unwrap_or_default();
    assert!(
        message.contains("no longer configured"),
        "friendly missing-model error expected, got: {last_turn}"
    );
    assert!(!message.contains("Unknown provider"), "{last_turn}");

    // 显式选择不存在的 provider 仍是原接口契约的 400。
    let (status, body) = request(
        &app,
        Method::PUT,
        "/side/session/model",
        Some(&json!({ "provider": "nope" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"]["message"], "Unknown provider: nope");
}
