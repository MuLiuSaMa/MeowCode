//! `PUT /session/model` 必须真正切换运行时的激活服务商（`runtime.ts:2665/2680`）。
//!
//! 曾经只落盘不切注册表：设置页显示已切到 DeepSeek 官方，下一回合仍打旧模型。

use std::path::{Path, PathBuf};

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use meow_server::config::Config;
use meow_server::turn_host::HostSession;
use serde_json::json;
use tower::ServiceExt;

const TOKEN: &str = "session-model-switch-token";

fn temp_root() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("meow-model-switch-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("sessions")).unwrap();
    std::fs::create_dir_all(dir.join("workspace")).unwrap();
    dir
}

fn prepare_session(root: &Path) -> PathBuf {
    let sessions = root.join("sessions");
    let path = sessions.join("session.jsonl");
    let mut session = HostSession::create(&path, root.join("workspace").to_str().unwrap()).unwrap();
    session.close().unwrap();
    std::fs::write(
        sessions.join("state.json"),
        json!({
            "version": 1,
            "lastSessionFile": path.to_str().unwrap(),
            "updatedAt": "2026-01-01T00:00:00.000Z",
        })
        .to_string(),
    )
    .unwrap();
    path
}

#[tokio::test]
async fn switching_provider_updates_the_live_registry() {
    unsafe {
        std::env::set_var(
            "MEOWCODE_PROVIDERS",
            json!([
                { "id": "official", "name": "Official", "baseUrl": "https://api.example.com",
                  "model": "deepseek-flash", "protocol": "anthropic-messages", "apiKey": "k" },
                { "id": "magpie/zen/free", "name": "Magpie", "baseUrl": "http://127.0.0.1:1/v1",
                  "model": "free", "protocol": "openai-chat-completions", "authStyle": "none" }
            ])
            .to_string(),
        );
        std::env::set_var("MEOWCODE_PROVIDER_ID", "magpie/zen/free");
    }
    meow_server::provider_registry::reseed_from_env();
    let root = temp_root();
    let _session = prepare_session(&root);
    let app = meow_server::build(&Config {
        token: TOKEN.to_owned(),
        port: 0,
        sessions_dir: root.join("sessions"),
        version: "1.7.0".to_owned(),
        workspace: root.join("workspace"),
        home_dir: root.join("home"),
    });

    // 只切 provider（设置页选择模型时走这条）：注册表必须跟着切
    let request = Request::builder()
        .method("PUT")
        .uri("/session/model")
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(json!({ "provider": "official" }).to_string()))
        .unwrap();
    let response = app.router.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let _ = response.into_body().collect().await;
    assert_eq!(
        meow_server::provider_registry::active_provider().unwrap()["id"],
        "official"
    );

    // setModel：目标模型覆盖内存表并保持激活
    let request = Request::builder()
        .method("PUT")
        .uri("/session/model")
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({ "provider": "official", "modelId": "deepseek-reasoner" }).to_string(),
        ))
        .unwrap();
    let response = app.router.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let _ = response.into_body().collect().await;
    let active = meow_server::provider_registry::active_provider().unwrap();
    assert_eq!(active["model"], "deepseek-reasoner");

    let _ = std::fs::remove_dir_all(&root);
}
