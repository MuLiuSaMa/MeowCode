//! 薄 Node 插件宿主桥的端到端测试：本机起一个桩宿主，验证 Rust 的转发与回退。
//!
//! 覆盖：`GET /plugins` 透传、命令展开（命中 / 未命中 / 宿主抛错）、动态工具定义与
//! 审批标记、按名执行、只读拒绝、无审批通道的 fail-closed、宿主离线时的本地兜底。

use axum::routing::{get, post};
use axum::{Json, Router};
use meow_core::tools::{ToolCallInput, ToolRunner};
use serde_json::{Value, json};

fn app() -> Router {
    Router::new()
        .route(
            "/plugins",
            get(|| async { Json(json!({ "plugins": [{ "id": "hello" }] })) }),
        )
        .route(
            "/internal/command-resolve",
            post(|Json(body): Json<Value>| async move {
                let text = body.get("text").and_then(Value::as_str).unwrap_or("");
                match text {
                    "/deploy x" => Json(json!({ "expanded": "Deploy x" })),
                    "/boom" => Json(json!({ "error": "boom" })),
                    _ => Json(json!({ "expanded": null })),
                }
            }),
        )
        .route(
            "/internal/plugins/tools",
            get(|| async {
                Json(json!({
                    "definitions": [
                        { "type": "function", "function": { "name": "hello_tool" } }
                    ],
                    "requiresApproval": { "hello_tool": false, "danger_tool": true, "stringy_tool": "not-a-bool" }
                }))
            }),
        )
        .route(
            "/internal/hooks/has",
            post(|Json(body): Json<Value>| async move {
                let name = body.get("name").and_then(Value::as_str).unwrap_or("");
                Json(json!({ "has": name == "tool_call" }))
            }),
        )
        .route(
            "/internal/tools/execute",
            post(|Json(body): Json<Value>| async move {
                let name = body.get("name").and_then(Value::as_str).unwrap_or("");
                if name == "reject_tool" {
                    return (
                        axum::http::StatusCode::BAD_REQUEST,
                        Json(json!({ "error": { "code": "not_found", "message": "boom" } })),
                    );
                }
                (
                    axum::http::StatusCode::OK,
                    Json(json!({ "ok": true, "output": format!("ran {name}") })),
                )
            }),
        )
}

async fn start_stub() -> String {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("stub peer binds");
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        axum::serve(listener, app()).await.unwrap();
    });
    format!("http://127.0.0.1:{port}")
}

fn set_peer(url: Option<String>) {
    meow_server::node_peer::set_url(url);
}

// blocking 客户端会占住调用线程，桩宿主必须跑在另一条 worker 上
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plugin_host_bridge_round_trips_and_falls_back() {
    // edition 2024：本测试进程独占，起线程前写一次
    unsafe {
        std::env::set_var("MEOWCODE_SERVER_TOKEN", "peer-test-token");
    }
    set_peer(None);
    assert!(meow_server::node_peer::dynamic_tool_definitions().is_none());
    assert!(meow_server::node_peer::resolve_command("/deploy x").is_none());

    let base = start_stub().await;
    set_peer(Some(base));

    let reply = meow_server::node_peer::proxy_get("/plugins").expect("the stub answers");
    assert_eq!(reply.status, 200);
    assert!(reply.body.contains("\"hello\""));

    assert_eq!(
        meow_server::node_peer::resolve_command("/deploy x"),
        Some(Some("Deploy x".to_owned()))
    );
    assert_eq!(
        meow_server::node_peer::resolve_command("/unknown"),
        Some(None)
    );
    assert_eq!(meow_server::node_peer::resolve_command("/boom"), None);

    let definitions = meow_server::node_peer::dynamic_tool_definitions().expect("definitions");
    assert_eq!(definitions[0]["function"]["name"], "hello_tool");
    assert_eq!(
        meow_server::node_peer::dynamic_tool_approval("hello_tool"),
        Some(false)
    );
    assert_eq!(
        meow_server::node_peer::dynamic_tool_approval("danger_tool"),
        Some(true)
    );
    assert_eq!(
        meow_server::node_peer::dynamic_tool_approval("unknown_tool"),
        None
    );
    // 非布尔按「需要审批」处理（宁严勿松）
    assert_eq!(
        meow_server::node_peer::dynamic_tool_approval("stringy_tool"),
        Some(true)
    );
    // hook 订阅查询：只有宿主声明装了的 event 才返回 true
    assert!(meow_server::node_peer::has_hook("tool_call"));
    assert!(!meow_server::node_peer::has_hook("tool_result"));
    // 宿主拒绝：错误文案取 `{ error: { message } }`
    let rejected =
        meow_server::node_peer::execute_dynamic_tool("reject_tool", "{}", "/tmp", true, false)
            .expect("the stub answers");
    assert_eq!(rejected, Err("boom".to_owned()));

    let workspace = std::env::temp_dir().join(format!("meow-peer-{}", std::process::id()));
    std::fs::create_dir_all(&workspace).unwrap();

    // full 档：直接转发执行
    let runner = meow_server::turn_host::HostToolRunner::new(
        &workspace,
        "full",
        meow_server::turn_host::AbortFlag::new(),
    );
    let call = |name: &str| ToolCallInput {
        id: "call-1".to_owned(),
        name: name.to_owned(),
        arguments: "{}".to_owned(),
    };
    let outcome = runner.execute(&call("hello_tool"));
    assert!(outcome.ok);
    assert_eq!(outcome.output, "ran hello_tool");

    // 只读会话里的 requiresApproval 动态工具：直接拒绝
    let read_only = meow_server::turn_host::HostToolRunner::new(
        &workspace,
        "read-only",
        meow_server::turn_host::AbortFlag::new(),
    );
    let blocked = read_only.execute(&call("danger_tool"));
    assert!(!blocked.ok);
    assert_eq!(
        blocked.output,
        "Tool danger_tool blocked: the session is in read-only mode."
    );

    // ask 档但没有审批通道：fail closed，不能静默执行
    let ask = meow_server::turn_host::HostToolRunner::new(
        &workspace,
        "ask",
        meow_server::turn_host::AbortFlag::new(),
    );
    let closed = ask.execute(&call("danger_tool"));
    assert!(!closed.ok);
    assert_eq!(
        closed.output,
        "Tool danger_tool blocked: approval is required but no approval channel is available."
    );

    // 未注册的名字仍落到本地分发
    let unknown = ask.execute(&call("not_a_plugin_tool"));
    assert!(!unknown.ok);
    assert_eq!(unknown.output, "Unknown tool: not_a_plugin_tool");

    set_peer(None);
    let _ = std::fs::remove_dir_all(&workspace);
}
