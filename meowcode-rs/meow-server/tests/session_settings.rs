//! 会话设置族六条路由的契约（↔ `src/server/server.ts`：`PUT/GET /session/permissions`
//! `:3456`/`:3472`、`PUT /session/mode` `:3670`、`PUT /session/agent-profile` `:3687`、
//! `PUT /session/architecture` `:3704`、`PUT /session/model` `:5123`）。
//!
//! 断言三类东西：
//!
//! 1. **响应字节**：状态码、错误码与 Node 文案逐字相同；
//! 2. **落盘条目**：追加到会话 JSONL 的 `session_settings` / `context_note` 的键序与取值
//!    （键序是契约——`approvalMode,providerId,model` 之类不能换成别处）；
//! 3. **广播**：`session_mode` / `agent_profile` 帧在响应前已经进了 `/event` 广播。
//!
//! provider 列表是进程级环境变量（`MEOWCODE_PROVIDERS` / `MEOWCODE_PROVIDER_ID`），与 Node
//! 启动时读的是同一组；这里用 `OnceLock` 只写一次，避免并行用例互相覆盖。

use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use axum::middleware;
use http_body_util::BodyExt;
use meow_server::events::EventHub;
use meow_server::{AppInner, AppState, auth, routes, routes_session_settings};
use meow_session::json::JsValue;
use meow_session::{CreateOptions, SessionStore};
use meow_store::SessionCatalog;
use serde_json::{Value, json};
use tower::ServiceExt;

const TOKEN: &str = "session-settings-test";

fn init_env() {
    static ENV: OnceLock<()> = OnceLock::new();
    ENV.get_or_init(|| {
        let providers = json!([
            {
                "id": "p1",
                "name": "P1",
                "protocol": "openai-chat-completions",
                "baseUrl": "http://127.0.0.1:1/v1",
                "model": "m1",
                "reasoningEffort": "high"
            },
            {
                "id": "p2",
                "name": "P2",
                "protocol": "openai-chat-completions",
                "baseUrl": "http://127.0.0.1:2/v1",
                "model": "m2"
            },
            {
                "id": "off",
                "name": "Off",
                "protocol": "openai-chat-completions",
                "baseUrl": "http://127.0.0.1:3/v1",
                "model": "m3",
                "enabled": false
            }
        ]);
        // 进程级环境：路由在请求时读，和 Node 启动时读的是同一组变量。
        unsafe {
            std::env::set_var("MEOWCODE_PROVIDERS", providers.to_string());
            std::env::set_var("MEOWCODE_PROVIDER_ID", "p1");
            std::env::set_var("MEOWCODE_MAGPIE_FILE", "");
            std::env::set_var("MEOWCODE_PROVIDER_PREFS", "");
        }
    });
}

/// 运行态 provider 注册表是进程级单例：每个用例开头会重播它，并行跑会互相串味，
/// 所以 fixture 生命周期内串行（用例都很短）。
static REGISTRY_SERIAL: Mutex<()> = Mutex::new(());

struct Fixture {
    router: Router,
    state: AppState,
    root: PathBuf,
    session: PathBuf,
    _serial: MutexGuard<'static, ()>,
}

fn fixture(name: &str) -> Fixture {
    let serial = REGISTRY_SERIAL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    init_env();
    // 运行时服务商表是进程级单例：每个用例开头重播，等价于 Node 的「新进程」。
    meow_server::provider_registry::reseed_from_env();
    let root = std::env::temp_dir().join(format!(
        "meow-session-settings-{}-{name}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("sessions")).expect("sessions dir");
    std::fs::create_dir_all(root.join("workspace")).expect("workspace dir");
    let session = root.join("sessions").join("s1.jsonl");
    let state = AppState {
        inner: Arc::new(AppInner {
            token: TOKEN.to_owned(),
            version: "1.7.0".to_owned(),
            catalog: Arc::new(SessionCatalog::new(root.join("sessions"))),
            events: Arc::new(EventHub::new()),
            workspace: root.join("workspace"),
            home_dir: root.clone(),
            diagnostics: std::sync::Arc::new(meow_core::diagnostics::TraceRing::new()),
        }),
    };
    let router = Router::new()
        .merge(routes_session_settings::router())
        .fallback(routes::not_found)
        .method_not_allowed_fallback(routes::not_found)
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth::require_token,
        ))
        .with_state(state.clone());
    Fixture {
        router,
        state,
        root,
        session,
        _serial: serial,
    }
}

impl Fixture {
    /// 造一个当前会话（头部 + 可选的 `session_settings`），并把 `state.json` 指过去。
    fn with_session(&self, settings: &[Value]) {
        let mut store = SessionStore::create(
            &self.session,
            self.root
                .join("workspace")
                .to_str()
                .expect("workspace is UTF-8"),
            &CreateOptions {
                id: Some("s1".to_owned()),
                ..CreateOptions::default()
            },
        )
        .expect("create session");
        for entry in settings {
            store
                .append_session_settings(
                    &JsValue::parse(&entry.to_string()).expect("settings are valid JSON"),
                )
                .expect("append session settings");
        }
        store.flush().expect("flush");
        store.close().expect("close");
        self.point_state_at_session();
    }

    fn point_state_at_session(&self) {
        let state = json!({
            "version": 1,
            "lastSessionFile": self.session.to_string_lossy().into_owned(),
        });
        std::fs::write(
            self.root.join("sessions").join("state.json"),
            state.to_string(),
        )
        .expect("write state.json");
    }

    fn raw_lines(&self) -> Vec<String> {
        let text = std::fs::read_to_string(&self.session).expect("read session");
        text.lines().map(str::to_owned).collect()
    }

    fn entries(&self) -> Vec<Value> {
        self.raw_lines()
            .iter()
            .map(|line| serde_json::from_str(line).expect("valid entry"))
            .collect()
    }

    /// 最后一条 `session_settings` 的键序尾巴（timestamp 之后的部分）。
    fn last_settings_tail(&self) -> String {
        let line = self
            .raw_lines()
            .into_iter()
            .rev()
            .find(|line| line.contains(r#""type":"session_settings""#))
            .expect("a session_settings entry");
        settings_tail(&line)
    }
}

/// 跳过 `{"type":…,"id":…,"parentId":…,"timestamp":"…"`，返回后面的键（以 `,` 开头）。
fn settings_tail(line: &str) -> String {
    let marker = r#""timestamp":""#;
    let at = line.find(marker).expect("timestamp field");
    let rest = &line[at + marker.len()..];
    let end = rest.find('"').expect("timestamp ends");
    rest[end + 1..].to_owned()
}

async fn send_raw(fixture: &Fixture, method: &str, path: &str, body: &str) -> (StatusCode, String) {
    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"));
    if !body.is_empty() {
        builder = builder.header(header::CONTENT_TYPE, "application/json");
    }
    let response = fixture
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

async fn send(
    fixture: &Fixture,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> (StatusCode, String) {
    let body = body.map_or_else(String::new, |value| value.to_string());
    send_raw(fixture, method, path, &body).await
}

fn cleanup(fixture: Fixture) {
    let _ = std::fs::remove_dir_all(&fixture.root);
}

// ---------------------------------------------------------------------------
// GET / PUT /session/permissions
// ---------------------------------------------------------------------------

#[tokio::test]
async fn permissions_default_to_auto_without_a_session() {
    let f = fixture("permissions-default");
    let (status, body) = send(&f, "GET", "/session/permissions", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, r#"{"mode":"auto"}"#);
    cleanup(f);
}

#[tokio::test]
async fn permissions_reject_modes_with_the_node_message() {
    let f = fixture("permissions-invalid");
    let (status, body) = send(
        &f,
        "PUT",
        "/session/permissions",
        Some(json!({"mode": "bogus"})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        body,
        r#"{"error":{"code":"invalid_request","message":"mode must be \"read-only\", \"ask\", \"auto\", or \"full\", got bogus"}}"#
    );

    let (_, body) = send(&f, "PUT", "/session/permissions", Some(json!({}))).await;
    assert!(body.contains("got undefined"), "{body}");
    let (_, body) = send(
        &f,
        "PUT",
        "/session/permissions",
        Some(json!({"mode": null})),
    )
    .await;
    assert!(body.contains("got null"), "{body}");

    // 没有会话 = 只回响应值（Node 改内存不落盘）
    let (status, body) = send(
        &f,
        "PUT",
        "/session/permissions",
        Some(json!({"mode": "default"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, r#"{"mode":"ask"}"#);
    assert!(!f.session.exists(), "no session file should be created");
    cleanup(f);
}

#[tokio::test]
async fn permissions_write_the_node_key_order_and_read_it_back() {
    let f = fixture("permissions-write");
    f.with_session(&[]);
    let (status, body) = send(
        &f,
        "PUT",
        "/session/permissions",
        Some(json!({"mode": "ask"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, r#"{"mode":"ask"}"#);
    assert_eq!(
        f.last_settings_tail(),
        r#","approvalMode":"ask","providerId":"p1","model":"m1"}"#
    );

    let (_, body) = send(&f, "GET", "/session/permissions", None).await;
    assert_eq!(body, r#"{"mode":"ask"}"#);

    // 旧客户端的 "default" 归一到 ask（响应与落盘都是归一后的值）
    let (status, body) = send(
        &f,
        "PUT",
        "/session/permissions",
        Some(json!({"mode": "default"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, r#"{"mode":"ask"}"#);
    assert_eq!(
        f.last_settings_tail(),
        r#","approvalMode":"ask","providerId":"p1","model":"m1"}"#
    );
    cleanup(f);
}

// ---------------------------------------------------------------------------
// PUT /session/mode
// ---------------------------------------------------------------------------

#[tokio::test]
async fn mode_rejects_unknown_values_with_the_node_message() {
    let f = fixture("mode-invalid");
    let (status, body) = send(&f, "PUT", "/session/mode", Some(json!({"mode": "PLAN"}))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        body,
        r#"{"error":{"code":"invalid_request","message":"mode must be \"default\", \"plan\", or \"goal\", got PLAN"}}"#
    );
    cleanup(f);
}

#[tokio::test]
async fn mode_writes_settings_then_one_mode_note_and_broadcasts() {
    let f = fixture("mode-write");
    f.with_session(&[]);
    let mut subscription = f.state.inner.events.subscribe();

    let (status, body) = send(&f, "PUT", "/session/mode", Some(json!({"mode": "plan"}))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, r#"{"mode":"plan"}"#);

    let entries = f.entries();
    let kinds: Vec<&str> = entries
        .iter()
        .map(|entry| entry.get("type").and_then(Value::as_str).unwrap())
        .collect();
    assert_eq!(kinds, ["session", "session_settings", "context_note"]);
    assert_eq!(f.last_settings_tail(), r#","mode":"plan"}"#);
    let note = &entries[2];
    assert_eq!(note.get("source").and_then(Value::as_str), Some("plan"));
    let content = note
        .get("content")
        .and_then(Value::as_str)
        .expect("note content");
    assert!(content.starts_with(
        "Runtime context: [mode] plan (supersedes earlier mode notes):\nPlan mode is active for this session.\n"
    ));
    assert!(content.ends_with("Do not implement anything in this mode."));
    // 模式注记的键序：source 在 content 之前（`appendContextNote`）
    let note_line = f.raw_lines().last().cloned().unwrap();
    assert!(note_line.contains(r#""source":"plan","content":"Runtime context: [mode] plan"#));

    let frame = subscription
        .receiver
        .try_recv()
        .expect("session_mode frame");
    assert!(frame.contains(r#""type":"session_mode""#), "{frame}");
    assert!(frame.contains(r#""sessionId":"s1""#), "{frame}");
    assert!(frame.contains(r#""mode":"plan""#), "{frame}");

    // 同一个模式再切一次：只追加 settings，不重复挂注记
    let (status, _) = send(&f, "PUT", "/session/mode", Some(json!({"mode": "plan"}))).await;
    assert_eq!(status, StatusCode::OK);
    let notes = f
        .entries()
        .iter()
        .filter(|entry| entry.get("type").and_then(Value::as_str) == Some("context_note"))
        .count();
    assert_eq!(notes, 1);

    // 切回 default：落盘，但不挂注记
    let (status, body) = send(&f, "PUT", "/session/mode", Some(json!({"mode": "default"}))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, r#"{"mode":"default"}"#);
    assert_eq!(f.last_settings_tail(), r#","mode":"default"}"#);
    let notes = f
        .entries()
        .iter()
        .filter(|entry| entry.get("type").and_then(Value::as_str) == Some("context_note"))
        .count();
    assert_eq!(notes, 1);
    cleanup(f);
}

#[tokio::test]
async fn goal_mode_gets_its_own_note() {
    let f = fixture("mode-goal");
    f.with_session(&[]);
    let (status, body) = send(&f, "PUT", "/session/mode", Some(json!({"mode": "goal"}))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, r#"{"mode":"goal"}"#);
    let note = f
        .entries()
        .into_iter()
        .rfind(|entry| entry.get("type").and_then(Value::as_str) == Some("context_note"))
        .expect("goal note");
    let content = note
        .get("content")
        .and_then(Value::as_str)
        .expect("note content");
    assert!(content.starts_with(
        "Runtime context: [mode] goal (supersedes earlier mode notes):\nGoal mode is active for this session."
    ));
    assert!(content.ends_with("state what is done, what remains, and what you need."));
    cleanup(f);
}

// ---------------------------------------------------------------------------
// PUT /session/agent-profile
// ---------------------------------------------------------------------------

#[tokio::test]
async fn agent_profile_writes_both_keys_and_broadcasts() {
    let f = fixture("profile-write");
    f.with_session(&[]);
    let mut subscription = f.state.inner.events.subscribe();
    let (status, body) = send(
        &f,
        "PUT",
        "/session/agent-profile",
        Some(json!({"profile": "minimal"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, r#"{"profile":"minimal"}"#);
    assert_eq!(
        f.last_settings_tail(),
        r#","agentProfile":"minimal","harnessArchitecture":""}"#
    );
    let frame = subscription
        .receiver
        .try_recv()
        .expect("agent_profile frame");
    assert!(frame.contains(r#""type":"agent_profile""#), "{frame}");
    assert!(frame.contains(r#""profile":"minimal""#), "{frame}");

    let (status, body) = send(
        &f,
        "PUT",
        "/session/agent-profile",
        Some(json!({"profile": "bogus"})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        body,
        r#"{"error":{"code":"invalid_request","message":"profile must be \"standard\", \"minimal\", or \"complex\", got bogus"}}"#
    );
    cleanup(f);
}

// ---------------------------------------------------------------------------
// PUT /session/architecture
// ---------------------------------------------------------------------------

#[tokio::test]
async fn architecture_writes_the_trimmed_id_and_rejects_builtin_tiers() {
    let f = fixture("architecture-write");
    f.with_session(&[]);
    let (status, body) = send(
        &f,
        "PUT",
        "/session/architecture",
        Some(json!({"id": "  custom-1  "})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, r#"{"architecture":"custom-1"}"#);
    assert_eq!(
        f.last_settings_tail(),
        r#","harnessArchitecture":"custom-1"}"#
    );

    let (status, body) = send(
        &f,
        "PUT",
        "/session/architecture",
        Some(json!({"id": "standard"})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        body,
        r#"{"error":{"code":"invalid_request","message":"builtin tiers are selected via agent-profile, not architecture"}}"#
    );

    let (status, body) = send(
        &f,
        "PUT",
        "/session/architecture",
        Some(json!({"id": "Bad Id"})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        body,
        r#"{"error":{"code":"invalid_request","message":"invalid architecture id: Bad Id"}}"#
    );
    cleanup(f);
}

#[tokio::test]
async fn clearing_the_architecture_falls_back_to_the_session_profile() {
    let f = fixture("architecture-clear");
    f.with_session(&[json!({"agentProfile": "minimal"})]);
    let (status, body) = send(
        &f,
        "PUT",
        "/session/architecture",
        Some(json!({"id": "custom-2"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, r#"{"architecture":"custom-2"}"#);

    let (status, body) = send(&f, "PUT", "/session/architecture", Some(json!({"id": ""}))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, r#"{"architecture":"minimal"}"#);
    assert_eq!(f.last_settings_tail(), r#","harnessArchitecture":""}"#);

    // 非字符串 id 与缺省 id 等价（Node 的 `typeof body.id === "string"`）
    let (status, body) = send(&f, "PUT", "/session/architecture", Some(json!({"id": 7}))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, r#"{"architecture":"minimal"}"#);
    cleanup(f);
}

// ---------------------------------------------------------------------------
// PUT /session/model
// ---------------------------------------------------------------------------

#[tokio::test]
async fn model_rejects_unknown_and_disabled_providers() {
    let f = fixture("model-invalid");
    f.with_session(&[]);
    let (status, body) = send(
        &f,
        "PUT",
        "/session/model",
        Some(json!({"provider": "nope", "modelId": "x"})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        body,
        r#"{"error":{"code":"invalid_request","message":"Unknown provider: nope"}}"#
    );

    let (status, body) = send(&f, "PUT", "/session/model", Some(json!({"modelId": "x"}))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body.contains("Unknown provider: undefined"), "{body}");

    let (status, body) = send(
        &f,
        "PUT",
        "/session/model",
        Some(json!({"provider": "off"})),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        body,
        r#"{"error":{"code":"invalid_request","message":"Provider is disabled: off"}}"#
    );
    cleanup(f);
}

#[tokio::test]
async fn setting_a_model_persists_through_the_active_provider() {
    let f = fixture("model-write");
    f.with_session(&[json!({"approvalMode": "full"})]);
    let before = f.raw_lines().len();

    let (status, body) = send(
        &f,
        "PUT",
        "/session/model",
        Some(json!({"provider": "p2", "modelId": "m9"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, r#"{"success":true}"#);
    assert_eq!(
        f.last_settings_tail(),
        r#","approvalMode":"full","providerId":"p2","model":"m9"}"#
    );
    assert_eq!(f.raw_lines().len(), before + 1);

    // 只切 provider（无 modelId）：也要记进本会话（旧对话不跟新对话的选择走；
    // 有意的产品口径，偏离 Node 的「setActiveProvider 不落盘」）
    let (status, body) = send(&f, "PUT", "/session/model", Some(json!({"provider": "p1"}))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, r#"{"success":true}"#);
    assert_eq!(f.raw_lines().len(), before + 2);
    assert_eq!(
        f.last_settings_tail(),
        r#","approvalMode":"full","providerId":"p1","model":"m1","reasoningEffort":"high"}"#
    );
    cleanup(f);
}

#[tokio::test]
async fn session_model_get_returns_the_remembered_selection() {
    let f = fixture("model-get");
    f.with_session(&[]);
    let (status, _) = send(&f, "PUT", "/session/model", Some(json!({"provider": "p2"}))).await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) = send(&f, "GET", "/session/model", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        r#"{"providerId":"p2","model":"m2","reasoningEffort":null}"#
    );
    cleanup(f);
}

#[tokio::test]
async fn disabled_model_targets_persist_the_first_enabled_provider() {
    let f = fixture("model-disabled-target");
    f.with_session(&[]);
    // setModel 不看 enabled：内存里目标被改成 m9，但 activeProvider() 落到第一个启用的 p1
    let (status, _) = send(
        &f,
        "PUT",
        "/session/model",
        Some(json!({"provider": "off", "modelId": "m9"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        f.last_settings_tail(),
        r#","approvalMode":"auto","providerId":"p1","model":"m1","reasoningEffort":"high"}"#
    );
    cleanup(f);
}

#[tokio::test]
async fn reasoning_effort_appends_a_second_entry() {
    let f = fixture("model-effort");
    f.with_session(&[]);
    let before = f.raw_lines().len();
    let (status, _) = send(
        &f,
        "PUT",
        "/session/model",
        Some(json!({"provider": "p2", "modelId": "m9", "reasoningEffort": "low"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let lines = f.raw_lines();
    assert_eq!(
        lines.len(),
        before + 2,
        "setModel + setReasoningEffort 各一条"
    );
    assert_eq!(
        settings_tail(&lines[before]),
        r#","approvalMode":"auto","providerId":"p2","model":"m9"}"#
    );
    assert_eq!(
        settings_tail(&lines[before + 1]),
        r#","approvalMode":"auto","providerId":"p2","model":"m9","reasoningEffort":"low"}"#
    );

    // null = 删除该键：仍然落一条，但没有 reasoningEffort
    let (status, _) = send(
        &f,
        "PUT",
        "/session/model",
        Some(json!({"provider": "p2", "reasoningEffort": null})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        f.last_settings_tail(),
        r#","approvalMode":"auto","providerId":"p2","model":"m9"}"#
    );
    cleanup(f);
}

#[tokio::test]
async fn model_without_a_session_still_validates_but_writes_nothing() {
    let f = fixture("model-no-session");
    let (status, body) = send(
        &f,
        "PUT",
        "/session/model",
        Some(json!({"provider": "p2", "modelId": "m9"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, r#"{"success":true}"#);
    assert!(!f.session.exists());
    cleanup(f);
}
