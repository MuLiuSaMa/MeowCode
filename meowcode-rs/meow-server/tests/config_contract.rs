//! `/config/*` 开关族的端到端契约（↔ `src/server/server.ts:4706-5092`）。
//!
//! 用法与 `tests/session_settings.rs` 相同：起本模块的 router（`router_with_settings`，注入
//! 一份独立的 [`RuntimeSettings`]），用 `tower::ServiceExt::oneshot` 打真实请求，断言
//! **响应原始字节**——状态码、错误码、错误文案、键序都不能只是「语义相同」。
//!
//! 期望值来源：用 `dist/server/server.js` 的 `startServer()` 起真实 Node 服务端，
//! 在 `MEOWCODE_WORKSPACE=""` 与全默认 env 下逐条录制（见 handoff）。因此下面很多
//! 字符串是 Node 的原样输出，不是按源码手抄的近似值。

use std::path::PathBuf;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use axum::middleware;
use http_body_util::BodyExt;
use meow_server::events::EventHub;
use meow_server::runtime_settings::{RuntimeSettings, node_platform};
use meow_server::{AppInner, AppState, auth, routes, routes_config};
use meow_store::SessionCatalog;
use serde_json::{Value, json};
use tower::ServiceExt;

const TOKEN: &str = "config-contract-test";

struct Fixture {
    router: Router,
    root: PathBuf,
    workspace: String,
}

impl Fixture {
    fn new(name: &str, settings: Arc<RuntimeSettings>, workspace: PathBuf) -> Self {
        let root = std::env::temp_dir().join(format!(
            "meow-config-contract-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("fixture root");
        std::fs::create_dir_all(root.join("sessions")).expect("sessions dir");
        let state = AppState {
            inner: Arc::new(AppInner {
                token: TOKEN.to_owned(),
                version: "1.6.0".to_owned(),
                catalog: Arc::new(SessionCatalog::new(root.join("sessions"))),
                events: Arc::new(EventHub::new()),
                workspace,
                home_dir: root.clone(),
                diagnostics: std::sync::Arc::new(meow_core::diagnostics::TraceRing::new()),
            }),
        };
        let workspace = state.inner.workspace.to_string_lossy().to_string();
        let router = Router::new()
            .merge(routes_config::router_with_settings(state.clone(), settings))
            .fallback(routes::not_found)
            .method_not_allowed_fallback(routes::not_found)
            .layer(middleware::from_fn_with_state(
                state.clone(),
                auth::require_token,
            ))
            .with_state(state);
        Self {
            router,
            root,
            workspace,
        }
    }

    fn defaults(name: &str) -> Self {
        Self::new(
            name,
            Arc::new(RuntimeSettings::defaults()),
            std::env::temp_dir().join("meow-config-ws"),
        )
    }

    fn with_empty_workspace(name: &str) -> Self {
        Self::new(
            name,
            Arc::new(RuntimeSettings::defaults()),
            PathBuf::from(""),
        )
    }

    async fn call(&self, method: &str, path: &str, body: Option<&str>) -> (StatusCode, String) {
        let mut builder = Request::builder()
            .method(method)
            .uri(path)
            .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
            .header(header::CONTENT_TYPE, "application/json");
        if body.is_none() {
            builder = builder.header(header::CONTENT_LENGTH, "0");
        }
        let request = builder
            .body(Body::from(body.unwrap_or("").to_owned()))
            .expect("request");
        let response = self
            .router
            .clone()
            .oneshot(request)
            .await
            .expect("response");
        let status = response.status();
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("body")
            .to_bytes();
        (status, String::from_utf8(bytes.to_vec()).expect("utf8"))
    }

    async fn get(&self, path: &str) -> (StatusCode, String) {
        self.call("GET", path, None).await
    }

    async fn put(&self, path: &str, body: &str) -> (StatusCode, String) {
        self.call("PUT", path, Some(body)).await
    }

    async fn post(&self, path: &str, body: &str) -> (StatusCode, String) {
        self.call("POST", path, Some(body)).await
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn invalid(message: &str) -> String {
    format!(
        r#"{{"error":{{"code":"invalid_request","message":{}}}}}"#,
        Value::String(message.to_owned())
    )
}

fn sandbox_expected(settings_before: &str, workspace: &str) -> String {
    // settings_before 是 `{...settings, platform, supported, workspace}` 的 settings 段。
    format!(
        "{{{settings_before},\"platform\":\"{}\",\"supported\":{},\"workspace\":{}}}",
        node_platform(),
        node_platform() == "win32",
        Value::String(workspace.to_owned())
    )
}

#[tokio::test]
async fn get_defaults_match_the_recorded_node_bodies() {
    let fixture = Fixture::defaults("get-defaults");
    let cases = [
        ("/config/memory", r#"{"enabled":true}"#),
        ("/config/memory-extraction", r#"{"enabled":true}"#),
        ("/config/learning", r#"{"enabled":false}"#),
        ("/config/provider-fallback", r#"{"enabled":false}"#),
        ("/config/aux-model", r#"{"providerId":null}"#),
        ("/config/proxy", r#"{"mode":"direct","url":""}"#),
        (
            "/config/instructions",
            r#"{"includeAgentsMd":true,"includeClaudeMd":true}"#,
        ),
        ("/config/speech-style", r#"{"style":"normal"}"#),
    ];
    for (path, expected) in cases {
        let (status, body) = fixture.get(path).await;
        assert_eq!(status, StatusCode::OK, "{path}");
        assert_eq!(body, expected, "{path}");
    }

    let (status, body) = fixture.get("/config/sandbox").await;
    assert_eq!(status, StatusCode::OK);
    let expected = sandbox_expected(
        r#""enabled":false,"mode":"workspace-write","writableRoots":[],"allowTemp":true,"grantTimeoutMs":120000,"confirmDelete":false"#,
        &fixture.workspace,
    );
    assert_eq!(body, expected);
}

#[tokio::test]
async fn env_initial_values_match_the_recorded_node_bodies() {
    let settings = RuntimeSettings::from_lookup(|key| {
        let value = match key {
            "MEOWCODE_MEMORY" => "0",
            "MEOWCODE_MEMORY_EXTRACTION" => "1",
            "MEOWCODE_SELF_LEARNING" => " TRUE ",
            "MEOWCODE_PROVIDER_FALLBACK" => "on",
            "MEOWCODE_AUX_PROVIDER_ID" => "  aux-1  ",
            "MEOWCODE_WEB_SEARCH_PROVIDER" => "deepseek-search-api",
            "MEOWCODE_WEB_FETCH_PROVIDER" => "http",
            "MEOWCODE_WEB_SEND_ORIGINAL_QUESTION" => "0",
            "MEOWCODE_WEB_DEEPSEEK_API_KEY" => "  sk-env  ",
            "MEOWCODE_PROXY_MODE" => "manual",
            "MEOWCODE_PROXY_URL" => "  http://u:p@host:8080/  ",
            "MEOWCODE_INCLUDE_AGENTS_MD" => "0",
            "MEOWCODE_INCLUDE_CLAUDE_MD" => "1",
            "MEOWCODE_SPEECH_STYLE" => " Tafei ",
            "MEOWCODE_SANDBOX" => {
                return Some(
                    json!({
                        "enabled": true,
                        "writableRoots": [std::env::temp_dir().join("meow-config-ws").to_string_lossy().to_string()],
                        "allowTemp": false,
                        "grantTimeoutMs": 5,
                        "confirmDelete": true,
                    })
                    .to_string(),
                );
            }
            _ => return None,
        };
        Some(value.to_owned())
    });
    let fixture = Fixture::new(
        "env-initial",
        Arc::new(settings),
        std::env::temp_dir().join("meow-config-ws"),
    );

    for (path, expected) in [
        ("/config/memory", r#"{"enabled":false}"#),
        ("/config/learning", r#"{"enabled":true}"#),
        ("/config/provider-fallback", r#"{"enabled":true}"#),
        ("/config/aux-model", r#"{"providerId":"aux-1"}"#),
        (
            "/config/proxy",
            r#"{"mode":"manual","url":"http://u:p@host:8080/"}"#,
        ),
        (
            "/config/instructions",
            r#"{"includeAgentsMd":false,"includeClaudeMd":true}"#,
        ),
        ("/config/speech-style", r#"{"style":"tafei"}"#),
    ] {
        let (status, body) = fixture.get(path).await;
        assert_eq!(status, StatusCode::OK, "{path}");
        assert_eq!(body, expected, "{path}");
    }

    // 沙箱 env：grantTimeoutMs 5 → clamp 到 10000；enabled 只在 win32 保留。
    let (status, body) = fixture.get("/config/sandbox").await;
    assert_eq!(status, StatusCode::OK);
    let expected = sandbox_expected(
        &format!(
            r#""enabled":{},"mode":"workspace-write","writableRoots":[{}],"allowTemp":false,"grantTimeoutMs":10000,"confirmDelete":true"#,
            node_platform() == "win32",
            Value::String(
                std::env::temp_dir()
                    .join("meow-config-ws")
                    .to_string_lossy()
                    .to_string()
            )
        ),
        &fixture.workspace,
    );
    assert_eq!(body, expected);
}

#[tokio::test]
async fn put_then_get_sees_the_new_value() {
    let fixture = Fixture::defaults("roundtrip");

    for (path, put_body, put_expected, get_expected) in [
        (
            "/config/memory",
            r#"{"enabled":false}"#,
            r#"{"enabled":false}"#,
            r#"{"enabled":false}"#,
        ),
        (
            "/config/memory-extraction",
            r#"{"enabled":true}"#,
            r#"{"enabled":true}"#,
            r#"{"enabled":true}"#,
        ),
        (
            "/config/learning",
            r#"{"enabled":true}"#,
            r#"{"enabled":true}"#,
            r#"{"enabled":true}"#,
        ),
        (
            "/config/provider-fallback",
            r#"{"enabled":true}"#,
            r#"{"enabled":true}"#,
            r#"{"enabled":true}"#,
        ),
        (
            "/config/aux-model",
            r#"{"providerId":"  p1  "}"#,
            r#"{"providerId":"p1"}"#,
            r#"{"providerId":"p1"}"#,
        ),
        (
            "/config/proxy",
            r#"{"mode":"manual","url":"  127.0.0.1:8080  "}"#,
            r#"{"mode":"manual","url":"127.0.0.1:8080"}"#,
            r#"{"mode":"manual","url":"127.0.0.1:8080"}"#,
        ),
        (
            "/config/speech-style",
            r#"{"style":"tafei"}"#,
            r#"{"style":"tafei"}"#,
            r#"{"style":"tafei"}"#,
        ),
    ] {
        let (status, body) = fixture.put(path, put_body).await;
        assert_eq!(status, StatusCode::OK, "{path}");
        assert_eq!(body, put_expected, "{path}");
        let (status, body) = fixture.get(path).await;
        assert_eq!(status, StatusCode::OK, "{path}");
        assert_eq!(body, get_expected, "{path}");
    }

    // 别名 PUT 之后，规范路径 GET 也必须是新值。
    let (_, body) = fixture.get("/config/memory").await;
    assert_eq!(body, r#"{"enabled":true}"#);

    // aux-model：空白串 → null（Node 的 `typeof === "string" && trim()` 分支）
    let (status, body) = fixture
        .put("/config/aux-model", r#"{"providerId":"   "}"#)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, r#"{"providerId":null}"#);

    // instructions：只带一个键，另一个保留旧值。
    let (status, body) = fixture
        .put("/config/instructions", r#"{"includeClaudeMd":false}"#)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, r#"{"includeAgentsMd":true,"includeClaudeMd":false}"#);
    let (_, body) = fixture.get("/config/instructions").await;
    assert_eq!(body, r#"{"includeAgentsMd":true,"includeClaudeMd":false}"#);
}

#[tokio::test]
async fn agent_limits_clamps_floors_and_ignores_other_profiles() {
    let fixture = Fixture::defaults("limits");
    let (status, body) = fixture
        .put(
            "/config/agent-limits",
            r#"{"limits":{"standard":0,"minimal":3.9,"complex":99,"extra":5}}"#,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        r#"{"limits":{"standard":1,"minimal":3,"complex":10}}"#
    );

    // 键序固定 standard/minimal/complex；非对象 → {}
    let (_, body) = fixture.put("/config/agent-limits", "{}").await;
    assert_eq!(body, r#"{"limits":{}}"#);
    let (_, body) = fixture
        .put("/config/agent-limits", r#"{"limits":[1]}"#)
        .await;
    assert_eq!(body, r#"{"limits":{}}"#);
}

#[tokio::test]
async fn web_options_keeps_current_values_for_invalid_enums() {
    let fixture = Fixture::defaults("web");
    let (status, body) = fixture
        .put(
            "/config/web-options",
            r#"{"searchProvider":"off","fetchProvider":"http","sendOriginalQuestion":false,"deepseekApiKey":"  sk  "}"#,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        r#"{"searchProvider":"off","fetchProvider":"http","sendOriginalQuestion":false,"hasDeepseekApiKey":true}"#
    );

    // 非法枚举保留旧值；key 不回显，只给 hasDeepseekApiKey。
    let (_, body) = fixture
        .put(
            "/config/web-options",
            r#"{"searchProvider":"bogus","fetchProvider":"bogus"}"#,
        )
        .await;
    assert_eq!(
        body,
        r#"{"searchProvider":"off","fetchProvider":"http","sendOriginalQuestion":false,"hasDeepseekApiKey":true}"#
    );

    // 空串 key 也算「给了字符串」，会覆盖成空。
    let (_, body) = fixture
        .put("/config/web-options", r#"{"deepseekApiKey":""}"#)
        .await;
    assert_eq!(
        body,
        r#"{"searchProvider":"off","fetchProvider":"http","sendOriginalQuestion":false,"hasDeepseekApiKey":false}"#
    );
}

#[tokio::test]
async fn bot_contributor_only_turns_on_with_a_hooks_dir() {
    let fixture = Fixture::defaults("bot-off");
    let (status, body) = fixture
        .put("/config/bot-contributor", r#"{"enabled":true}"#)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, r#"{"enabled":false}"#);

    let hooks = Arc::new(RuntimeSettings::from_lookup(|key| match key {
        "MEOWCODE_BOT_CONTRIBUTOR" => Some("1".to_owned()),
        "MEOWCODE_GIT_HOOKS_DIR" => Some("C:\\hooks".to_owned()),
        _ => None,
    }));
    let fixture = Fixture::new("bot-on", hooks, PathBuf::from(""));
    let (status, body) = fixture
        .put("/config/bot-contributor", r#"{"enabled":true}"#)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, r#"{"enabled":true}"#);
    // `enabled === true`：数字 1 不算。
    let (_, body) = fixture
        .put("/config/bot-contributor", r#"{"enabled":1}"#)
        .await;
    assert_eq!(body, r#"{"enabled":false}"#);
}

#[tokio::test]
async fn put_400_branches_match_node_byte_for_byte() {
    let fixture = Fixture::defaults("errors");
    let bool_error = invalid("enabled must be a boolean");
    let cases = [
        ("/config/memory", "{}"),
        ("/config/memory", r#"{"enabled":"yes"}"#),
        ("/config/memory-extraction", r#"{"enabled":1}"#),
        ("/config/learning", r#"{"enabled":1}"#),
        ("/config/provider-fallback", r#"{"enabled":"x"}"#),
        ("/config/aux-model", r#"{"providerId":123}"#),
        ("/config/aux-model", "{}"),
        ("/config/instructions", r#"{"includeAgentsMd":"x"}"#),
        ("/config/speech-style", r#"{"style":"bogus"}"#),
        ("/config/proxy", r#"{"mode":"bogus"}"#),
    ];
    for (path, body) in cases {
        let (status, response) = fixture.put(path, body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{path} {body}");
        let expected = match path {
            "/config/instructions" => {
                invalid("includeAgentsMd or includeClaudeMd must be a boolean")
            }
            "/config/speech-style" => invalid(r#"style must be "normal", "tafei" or "dazui""#),
            "/config/proxy" => invalid("mode must be direct|system|manual"),
            "/config/aux-model" => invalid("providerId must be a string or null"),
            _ => bool_error.clone(),
        };
        assert_eq!(response, expected, "{path} {body}");
    }
}

#[tokio::test]
async fn sandbox_put_validates_in_node_order() {
    let fixture = Fixture::defaults("sandbox-errors");

    let (status, body) = fixture.put("/config/sandbox", r#"{"enabled":"yes"}"#).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body, invalid("enabled must be a boolean"));

    let (status, body) = fixture
        .put("/config/sandbox", r#"{"confirmDelete":1}"#)
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body, invalid("confirmDelete must be a boolean"));

    // 不存在的绝对路径（Windows 与 POSIX 都能判定）。
    let missing = std::env::temp_dir()
        .join("meow-config-missing-root-does-not-exist")
        .to_string_lossy()
        .to_string();
    let body_json = json!({ "writableRoots": [missing] }).to_string();
    let (status, body) = fixture.put("/config/sandbox", &body_json).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        body,
        invalid(&format!(
            "writable root is not an existing directory: {missing}"
        ))
    );

    // 非绝对路径：错误文案里的路径是原始字符串。
    let (status, body) = fixture
        .put("/config/sandbox", r#"{"writableRoots":["relative\\x"]}"#)
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        body,
        invalid(r"writable root is not an existing directory: relative\x")
    );

    // enabled:false 不需要探针，任何平台都回 200。
    let (status, body) = fixture.put("/config/sandbox", r#"{"enabled":false}"#).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        sandbox_expected(
            r#""enabled":false,"mode":"workspace-write","writableRoots":[],"allowTemp":true,"grantTimeoutMs":120000,"confirmDelete":false"#,
            &fixture.workspace,
        )
    );

    // 数值归一化：12345.6 → round → 12346；allowTemp/confirmDelete 直接覆盖；
    // 非字符串 root 被 filter 掉（Node 的 `filter(typeof === "string")`）。
    let root = fixture.root.to_string_lossy().to_string();
    let body_json = json!({
        "writableRoots": [root.clone(), 7],
        "allowTemp": false,
        "grantTimeoutMs": 12345.6,
        "confirmDelete": true,
    })
    .to_string();
    let (status, body) = fixture.put("/config/sandbox", &body_json).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        sandbox_expected(
            &format!(
                r#""enabled":false,"mode":"workspace-write","writableRoots":[{}],"allowTemp":false,"grantTimeoutMs":12346,"confirmDelete":true"#,
                Value::String(root)
            ),
            &fixture.workspace,
        )
    );

    // PUT 后 GET 看到同一份设置。
    let (_, body) = fixture.get("/config/sandbox").await;
    assert_eq!(
        body,
        sandbox_expected(
            &format!(
                r#""enabled":false,"mode":"workspace-write","writableRoots":[{}],"allowTemp":false,"grantTimeoutMs":12346,"confirmDelete":true"#,
                Value::String(fixture.root.to_string_lossy().to_string())
            ),
            &fixture.workspace,
        )
    );
}

#[tokio::test]
async fn sandbox_probe_and_revoke_require_a_workspace() {
    let fixture = Fixture::with_empty_workspace("sandbox-no-ws");
    for path in ["/config/sandbox/probe", "/config/sandbox/revoke"] {
        let (status, body) = fixture.post(path, "{}").await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{path}");
        assert_eq!(body, invalid("workspace is required"), "{path}");
    }
    // PUT 开启时 workspace 为空也先回 400（win32 上探针在 workspace 检查之后）。
    if node_platform() == "win32" {
        let (status, body) = fixture.put("/config/sandbox", r#"{"enabled":true}"#).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body, invalid("workspace is required"));
    }
}

#[cfg(not(windows))]
#[tokio::test]
async fn sandbox_probe_reports_not_win32_without_touching_the_runner() {
    let fixture = Fixture::defaults("sandbox-probe");
    let (status, body) = fixture.post("/config/sandbox/probe", "{}").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        format!(
            r#"{{"ok":false,"detail":"The command sandbox is only available on Windows.","durationMs":0,"backend":"windows-acl","workspace":{}}}"#,
            Value::String(fixture.workspace.clone())
        )
    );
    let (status, body) = fixture.post("/config/sandbox/revoke", "{}").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        format!(
            r#"{{"ok":false,"revoked":false,"detail":"The command sandbox is only available on Windows.","durationMs":0}}"#
        )
    );
}

#[tokio::test]
async fn unauthenticated_requests_are_rejected_before_any_handler() {
    let fixture = Fixture::defaults("auth");
    let request = Request::builder()
        .method("GET")
        .uri("/config/memory")
        .body(Body::empty())
        .expect("request");
    let response = fixture
        .router
        .clone()
        .oneshot(request)
        .await
        .expect("response");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("body")
        .to_bytes();
    assert_eq!(
        String::from_utf8_lossy(&bytes).into_owned(),
        r#"{"error":{"code":"unauthorized","message":"Missing or invalid server token."}}"#
    );
}
