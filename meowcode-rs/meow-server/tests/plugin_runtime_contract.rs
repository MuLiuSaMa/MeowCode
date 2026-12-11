//! 插件运行态 9 条路由的端到端契约（↔ `src/server/server.ts:3777-4182`、`:4556-4565`）。
//!
//! 每个用例都走 `meow_server::build` 的**真实路由表**（鉴权、body 上限、404 fallback 全在），
//! 用临时 home / workspace 造真实插件树与 `mcp.json`，然后逐字节比较响应体。
//!
//! 期望值来源：
//! - `plugin-data` 的字节由 Node 的真实 `createPluginStorage` 跑出来
//!   （`node --experimental-strip-types`，见 handoff 的证据段）；
//! - `GET /marketplace/mcp/installed` 的形状/排序对照 `src/server/marketplace.test.ts:490-525`；
//! - 错误码与文案逐字抄自 `server.ts` 的 `sendError` 调用。
//!
//! 环境变量与进程内禁用清单是全局的：本文件的用例全部先拿 [`env_lock`] 串行执行，
//! 且每个用例开头把禁用清单清空（`POST /plugins/disabled`）。
//!
//! **接线前提**：`lib.rs` 的 `pub mod routes_plugin_runtime;` + `.merge(...)` 由主线程
//! 按 handoff 贴入；未接线时这些用例会得到 404。

use std::path::PathBuf;
use std::sync::Once;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use meow_server::config::Config;
use serde_json::Value;
use tokio::sync::{Mutex, MutexGuard};
use tower::ServiceExt;

const TOKEN: &str = "plugin-runtime-token";

async fn env_lock() -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::const_new(());
    LOCK.lock().await
}

fn silence_hooks() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| meow_server::hooks::set_sink(|_| {}));
}

/// 临时目录 + 一套空插件根。
struct Fixture {
    root: PathBuf,
    home: PathBuf,
    workspace: PathBuf,
    builtin: PathBuf,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let root =
            std::env::temp_dir().join(format!("meow-plugin-runtime-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let fixture = Self {
            home: root.join("home"),
            workspace: root.join("workspace"),
            builtin: root.join("builtin"),
            root,
        };
        for dir in [&fixture.home, &fixture.workspace, &fixture.builtin] {
            std::fs::create_dir_all(dir).expect("临时目录必须可创建");
        }
        std::fs::create_dir_all(fixture.root.join("sessions")).expect("sessions 必须可创建");
        fixture
    }

    fn put(&self, relative: &str, text: &str) -> PathBuf {
        let file = relative
            .split('/')
            .filter(|part| !part.is_empty())
            .fold(self.root.clone(), |base, part| base.join(part));
        if let Some(parent) = file.parent() {
            std::fs::create_dir_all(parent).expect("父目录必须可创建");
        }
        std::fs::write(&file, text).expect("fixture 文件必须可写");
        file
    }

    fn home_path(&self, relative: &str) -> PathBuf {
        relative
            .split('/')
            .filter(|part| !part.is_empty())
            .fold(self.home.clone(), |base, part| base.join(part))
    }

    fn app(&self) -> Router {
        silence_hooks();
        // 内置插件根留空：否则会扫到桌面端注入的目录，响应体不再可预测
        // SAFETY: 用例持有 env_lock，本文件内没有并发读写。
        unsafe {
            std::env::set_var(
                "MEOWCODE_BUILTIN_PLUGINS_DIR",
                self.builtin.to_str().expect("临时目录必须是 UTF-8"),
            );
        }
        meow_server::build(&Config {
            token: TOKEN.to_owned(),
            port: 0,
            sessions_dir: self.root.join("sessions"),
            version: meow_protocol::APP_VERSION.to_owned(),
            workspace: self.workspace.clone(),
            home_dir: self.home.clone(),
        })
        .router
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

async fn call(app: &Router, method: &str, path: &str, body: Option<&str>) -> (StatusCode, String) {
    let builder = Request::builder()
        .method(method)
        .uri(path)
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"));
    let request = match body {
        Some(text) => builder
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(text.to_owned()))
            .unwrap(),
        None => builder.body(Body::empty()).unwrap(),
    };
    let response = app
        .clone()
        .oneshot(request)
        .await
        .expect("router 必须能应答");
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        String::from_utf8(bytes.to_vec()).expect("响应必须是 UTF-8"),
    )
}

async fn expect(
    app: &Router,
    method: &str,
    path: &str,
    body: Option<&str>,
    status: StatusCode,
    expected: &str,
) {
    let (actual_status, actual) = call(app, method, path, body).await;
    assert_eq!(actual_status, status, "{method} {path} → {actual}");
    assert_eq!(actual, expected, "{method} {path}");
}

/// 每个用例开头清空禁用清单，避免上一个用例的进程内状态泄漏。
async fn reset_disabled(app: &Router) {
    let (status, body) = call(app, "POST", "/plugins/disabled", Some(r#"{"disabled":[]}"#)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

// ---------------------------------------------------------------------------
// /plugins/{id}/storage
// ---------------------------------------------------------------------------

#[tokio::test]
async fn storage_roundtrip_matches_node_bytes() {
    let _lock = env_lock().await;
    let fixture = Fixture::new("storage-roundtrip");
    // 单文件插件（无 plugin.json）＝权限全开的旧插件
    fixture.put(
        "home/.meowcode/plugins/demo.js",
        "export default () => ({});\n",
    );
    let app = fixture.app();
    reset_disabled(&app).await;

    expect(
        &app,
        "POST",
        "/plugins/demo/storage",
        Some(r#"{"key":"b","value":2}"#),
        StatusCode::OK,
        r#"{"ok":true}"#,
    )
    .await;
    expect(
        &app,
        "POST",
        "/plugins/demo/storage",
        Some(r#"{"key":"a","value":"x"}"#),
        StatusCode::OK,
        r#"{"ok":true}"#,
    )
    .await;

    let file = fixture.home_path(".meowcode/plugin-data/demo.json");
    assert_eq!(
        std::fs::read_to_string(&file).expect("插件数据必须落盘"),
        "{\n  \"b\": 2,\n  \"a\": \"x\"\n}"
    );

    expect(
        &app,
        "GET",
        "/plugins/demo/storage?key=a",
        None,
        StatusCode::OK,
        r#"{"ok":true,"value":"x"}"#,
    )
    .await;
    // `{ ok: true, value: undefined }` → value 键被省略，不是 null
    expect(
        &app,
        "GET",
        "/plugins/demo/storage?key=missing",
        None,
        StatusCode::OK,
        r#"{"ok":true}"#,
    )
    .await;

    expect(
        &app,
        "DELETE",
        "/plugins/demo/storage?key=a",
        None,
        StatusCode::OK,
        r#"{"ok":true}"#,
    )
    .await;
    assert_eq!(
        std::fs::read_to_string(&file).expect("删除后必须仍是合法文件"),
        "{\n  \"b\": 2\n}"
    );
    // 删除不存在的键：不写盘，字节不变
    expect(
        &app,
        "DELETE",
        "/plugins/demo/storage?key=missing",
        None,
        StatusCode::OK,
        r#"{"ok":true}"#,
    )
    .await;
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "{\n  \"b\": 2\n}");

    // 没有 value 键 = `data[key] = undefined`：键消失，但文件仍被写（Node 会写成 `{}`）
    expect(
        &app,
        "POST",
        "/plugins/demo/storage",
        Some(r#"{"key":"b"}"#),
        StatusCode::OK,
        r#"{"ok":true}"#,
    )
    .await;
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "{}");
}

#[tokio::test]
async fn storage_error_branches() {
    let _lock = env_lock().await;
    let fixture = Fixture::new("storage-errors");
    fixture.put(
        "home/.meowcode/plugins/demo.js",
        "export default () => ({});\n",
    );
    let app = fixture.app();
    reset_disabled(&app).await;

    // 未知插件 id / 被禁用插件：404 plugin not found
    expect(
        &app,
        "GET",
        "/plugins/ghost/storage?key=x",
        None,
        StatusCode::NOT_FOUND,
        r#"{"error":{"code":"not_found","message":"plugin not found"}}"#,
    )
    .await;
    expect(
        &app,
        "POST",
        "/plugins/ghost/storage",
        Some(r#"{"key":"x"}"#),
        StatusCode::NOT_FOUND,
        r#"{"error":{"code":"not_found","message":"plugin not found"}}"#,
    )
    .await;

    for path in [
        "/plugins/demo/storage",
        "/plugins/demo/storage?key=",
        "/plugins/demo/storage?other=x",
    ] {
        expect(
            &app,
            "GET",
            path,
            None,
            StatusCode::BAD_REQUEST,
            r#"{"error":{"code":"invalid_request","message":"key is required"}}"#,
        )
        .await;
    }
    expect(
        &app,
        "DELETE",
        "/plugins/demo/storage",
        None,
        StatusCode::BAD_REQUEST,
        r#"{"error":{"code":"invalid_request","message":"key is required"}}"#,
    )
    .await;
    for body in [r#"{}"#, r#"{"key":""}"#, r#"{"key":1}"#, r#"[]"#] {
        expect(
            &app,
            "POST",
            "/plugins/demo/storage",
            Some(body),
            StatusCode::BAD_REQUEST,
            r#"{"error":{"code":"invalid_request","message":"key is required"}}"#,
        )
        .await;
    }

    // 坏 JSON：Node 落外层 catch 的 400 invalid_request；message 是 V8 原文，Rust 是 serde，
    // 只断言状态码与错误码（文案偏差已写进模块文档）
    let (status, body) = call(&app, "POST", "/plugins/demo/storage", Some("{bad")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let parsed: Value = serde_json::from_str(&body).expect("必须是 JSON");
    assert_eq!(parsed["error"]["code"], "invalid_request");
}

#[tokio::test]
async fn storage_requires_the_storage_permission() {
    let _lock = env_lock().await;
    let fixture = Fixture::new("storage-permission");
    fixture.put(
        "home/.meowcode/plugins/locked/plugin.json",
        r#"{"id":"locked","version":"1.0.0","apiVersion":2,"permissions":["ui"]}"#,
    );
    fixture.put(
        "home/.meowcode/plugins/locked/index.js",
        "export default () => ({});\n",
    );
    let app = fixture.app();
    reset_disabled(&app).await;

    expect(
        &app,
        "GET",
        "/plugins/locked/storage?key=x",
        None,
        StatusCode::FORBIDDEN,
        r#"{"error":{"code":"forbidden","message":"plugin did not declare the \"storage\" permission"}}"#,
    )
    .await;
    expect(
        &app,
        "DELETE",
        "/plugins/locked/storage?key=x",
        None,
        StatusCode::FORBIDDEN,
        r#"{"error":{"code":"forbidden","message":"plugin did not declare the \"storage\" permission"}}"#,
    )
    .await;
    assert!(
        !fixture
            .home_path(".meowcode/plugin-data/locked.json")
            .exists(),
        "权限校验失败不能碰插件数据文件"
    );
}

// ---------------------------------------------------------------------------
// /plugins/{id}/ui-error
// ---------------------------------------------------------------------------

#[tokio::test]
async fn ui_error_records_without_touching_plugins() {
    let _lock = env_lock().await;
    let fixture = Fixture::new("ui-error");
    let app = fixture.app();

    // 不校验插件是否存在
    let mut bodies: Vec<String> = vec![
        r#"{"message":"boom","slot":"panel"}"#.to_owned(),
        r#"{"message":""}"#.to_owned(),
        r#"{}"#.to_owned(),
        "{not json".to_owned(),
    ];
    bodies.push(format!(r#"{{"message":"{}"}}"#, "x".repeat(2500)));
    for body in &bodies {
        expect(
            &app,
            "POST",
            "/plugins/ghost/ui-error",
            Some(body.as_str()),
            StatusCode::OK,
            r#"{"ok":true}"#,
        )
        .await;
    }
    assert!(
        !fixture.home_path(".meowcode/plugin-data").exists(),
        "ui-error 只进内存环形缓冲，不写插件数据"
    );
}

// ---------------------------------------------------------------------------
// /config/hooks
// ---------------------------------------------------------------------------

#[tokio::test]
async fn config_hooks_updates_the_two_env_vars() {
    let _lock = env_lock().await;
    let fixture = Fixture::new("config-hooks");
    let app = fixture.app();
    let previous_mode = std::env::var("MEOWCODE_HOOKS_RUN_MODE").ok();
    let previous_scope = std::env::var("MEOWCODE_CC_HOOKS_SCOPE").ok();

    expect(
        &app,
        "POST",
        "/config/hooks",
        Some(r#"{"runMode":"ask","includeWorkspace":true}"#),
        StatusCode::OK,
        r#"{"ok":true}"#,
    )
    .await;
    assert_eq!(std::env::var("MEOWCODE_HOOKS_RUN_MODE").unwrap(), "ask");
    assert_eq!(
        std::env::var("MEOWCODE_CC_HOOKS_SCOPE").unwrap(),
        r#"{"user":true,"workspace":true}"#
    );

    expect(
        &app,
        "POST",
        "/config/hooks",
        Some(r#"{"runMode":"auto","includeWorkspace":false}"#),
        StatusCode::OK,
        r#"{"ok":true}"#,
    )
    .await;
    assert_eq!(
        std::env::var("MEOWCODE_CC_HOOKS_SCOPE").unwrap(),
        r#"{"user":true,"workspace":false}"#
    );

    // 坏 JSON 被 .catch(() => ({})) 吃掉：两条 env 都不动
    expect(
        &app,
        "POST",
        "/config/hooks",
        Some("{bad"),
        StatusCode::OK,
        r#"{"ok":true}"#,
    )
    .await;

    expect(
        &app,
        "POST",
        "/config/hooks",
        Some(r#"{"runMode":"sometimes"}"#),
        StatusCode::BAD_REQUEST,
        r#"{"error":{"code":"invalid_request","message":"runMode must be auto or ask"}}"#,
    )
    .await;
    expect(
        &app,
        "POST",
        "/config/hooks",
        Some(r#"{"runMode":null}"#),
        StatusCode::BAD_REQUEST,
        r#"{"error":{"code":"invalid_request","message":"runMode must be auto or ask"}}"#,
    )
    .await;
    expect(
        &app,
        "POST",
        "/config/hooks",
        Some(r#"{"includeWorkspace":"yes"}"#),
        StatusCode::BAD_REQUEST,
        r#"{"error":{"code":"invalid_request","message":"includeWorkspace must be a boolean"}}"#,
    )
    .await;

    unsafe {
        match previous_mode {
            Some(value) => std::env::set_var("MEOWCODE_HOOKS_RUN_MODE", value),
            None => std::env::remove_var("MEOWCODE_HOOKS_RUN_MODE"),
        }
        match previous_scope {
            Some(value) => std::env::set_var("MEOWCODE_CC_HOOKS_SCOPE", value),
            None => std::env::remove_var("MEOWCODE_CC_HOOKS_SCOPE"),
        }
    }
}

// ---------------------------------------------------------------------------
// /plugins/disabled、/plugins/reload
// ---------------------------------------------------------------------------

#[tokio::test]
async fn disabled_and_reload_empty_shape_is_byte_exact() {
    let _lock = env_lock().await;
    let fixture = Fixture::new("disabled-empty");
    let app = fixture.app();

    // 键序 = Node 对象字面量的赋值顺序；这些路由没有 mcpErrors
    expect(
        &app,
        "POST",
        "/plugins/disabled",
        Some(r#"{"disabled":[]}"#),
        StatusCode::OK,
        r#"{"plugins":[],"errors":[],"mcp":{},"commands":[]}"#,
    )
    .await;
    expect(
        &app,
        "POST",
        "/plugins/reload",
        None,
        StatusCode::OK,
        r#"{"plugins":[],"errors":[],"mcp":{},"commands":[]}"#,
    )
    .await;
    // 空 body → {} → disabled 不是数组
    expect(
        &app,
        "POST",
        "/plugins/disabled",
        None,
        StatusCode::BAD_REQUEST,
        r#"{"error":{"code":"invalid_request","message":"disabled must be an array"}}"#,
    )
    .await;
    expect(
        &app,
        "POST",
        "/plugins/disabled",
        Some(r#"{"disabled":"demo"}"#),
        StatusCode::BAD_REQUEST,
        r#"{"error":{"code":"invalid_request","message":"disabled must be an array"}}"#,
    )
    .await;
    // 非字符串与空白串被过滤，不算错误
    expect(
        &app,
        "POST",
        "/plugins/disabled",
        Some(r#"{"disabled":[1,"  ",null]}"#),
        StatusCode::OK,
        r#"{"plugins":[],"errors":[],"mcp":{},"commands":[]}"#,
    )
    .await;
}

#[tokio::test]
async fn disabled_hides_the_plugin_and_storage_404s() {
    let _lock = env_lock().await;
    let fixture = Fixture::new("disabled-hides");
    fixture.put(
        "home/.meowcode/plugins/demo.js",
        "export default () => ({});\n",
    );
    let app = fixture.app();

    let (status, body) = call(
        &app,
        "POST",
        "/plugins/disabled",
        Some(r#"{"disabled":["demo"]}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let parsed: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(parsed["plugins"][0]["id"], "demo");
    assert_eq!(parsed["plugins"][0]["enabled"], false);
    assert!(parsed.get("mcpErrors").is_none());

    expect(
        &app,
        "GET",
        "/plugins/demo/storage?key=x",
        None,
        StatusCode::NOT_FOUND,
        r#"{"error":{"code":"not_found","message":"plugin not found"}}"#,
    )
    .await;

    reset_disabled(&app).await;
    expect(
        &app,
        "GET",
        "/plugins/demo/storage?key=x",
        None,
        StatusCode::OK,
        r#"{"ok":true}"#,
    )
    .await;
}

// ---------------------------------------------------------------------------
// /plugins/mcp-credentials
// ---------------------------------------------------------------------------

#[tokio::test]
async fn mcp_credentials_whitelist_and_response_shape() {
    let _lock = env_lock().await;
    let fixture = Fixture::new("mcp-credentials");
    let app = fixture.app();
    let previous = std::env::var("MEOWCODE_GITHUB_TOKEN").ok();

    // 值会 trim；响应是 { ok, plugins, errors, mcp, commands }
    expect(
        &app,
        "POST",
        "/plugins/mcp-credentials",
        Some(r#"{"env":{"MEOWCODE_GITHUB_TOKEN":"  tok  "}}"#),
        StatusCode::OK,
        r#"{"ok":true,"plugins":[],"errors":[],"mcp":{},"commands":[]}"#,
    )
    .await;
    assert_eq!(std::env::var("MEOWCODE_GITHUB_TOKEN").unwrap(), "tok");

    // null 或空串 → 删除环境变量
    expect(
        &app,
        "POST",
        "/plugins/mcp-credentials",
        Some(r#"{"env":{"MEOWCODE_GITHUB_TOKEN":null}}"#),
        StatusCode::OK,
        r#"{"ok":true,"plugins":[],"errors":[],"mcp":{},"commands":[]}"#,
    )
    .await;
    assert!(std::env::var("MEOWCODE_GITHUB_TOKEN").is_err());

    expect(
        &app,
        "POST",
        "/plugins/mcp-credentials",
        Some(r#"{}"#),
        StatusCode::BAD_REQUEST,
        r#"{"error":{"code":"invalid_request","message":"env is required"}}"#,
    )
    .await;
    expect(
        &app,
        "POST",
        "/plugins/mcp-credentials",
        Some(r#"{"env":{}}"#),
        StatusCode::BAD_REQUEST,
        r#"{"error":{"code":"invalid_request","message":"env is required"}}"#,
    )
    .await;
    expect(
        &app,
        "POST",
        "/plugins/mcp-credentials",
        Some(r#"{"env":{"PATH":"x"}}"#),
        StatusCode::BAD_REQUEST,
        r#"{"error":{"code":"invalid_request","message":"unsupported credential env: PATH"}}"#,
    )
    .await;
    expect(
        &app,
        "POST",
        "/plugins/mcp-credentials",
        Some(r#"{"env":{"MEOWCODE_GITHUB_TOKEN":1}}"#),
        StatusCode::BAD_REQUEST,
        r#"{"error":{"code":"invalid_request","message":"MEOWCODE_GITHUB_TOKEN must be a string or null"}}"#,
    )
    .await;

    unsafe {
        match previous {
            Some(value) => std::env::set_var("MEOWCODE_GITHUB_TOKEN", value),
            None => std::env::remove_var("MEOWCODE_GITHUB_TOKEN"),
        }
    }
}

// ---------------------------------------------------------------------------
// /plugins/mcp/authorize、/plugins/mcp/revoke
// ---------------------------------------------------------------------------

#[tokio::test]
async fn mcp_authorize_and_revoke_branches() {
    let _lock = env_lock().await;
    let fixture = Fixture::new("mcp-oauth");
    fixture.put(
        "home/.meowcode/mcp.json",
        r#"{"mcpServers":{"stdio":{"command":"npx"},"oauth":{"url":"https://example.com/mcp"}}}"#,
    );
    fixture.put(
        "home/.meowcode/mcp-oauth/oauth.json",
        // 真实 token 文件的 server URL 存在 `issuer` 键（`saveCodeVerifier` 写的）；
        // 不匹配时 Node 与 Rust 都会整份作废，所以这里必须写 iss 才能验「只清 token」
        r#"{"issuer":"https://example.com/mcp","tokens":{"access_token":"t"},"clientInformation":{"client_id":"c"}}"#,
    );
    let app = fixture.app();
    reset_disabled(&app).await;

    for route in ["authorize", "revoke"] {
        let path = format!("/plugins/mcp/{route}");
        expect(
            &app,
            "POST",
            &path,
            Some(r#"{}"#),
            StatusCode::BAD_REQUEST,
            r#"{"error":{"code":"invalid_request","message":"name is required"}}"#,
        )
        .await;
        expect(
            &app,
            "POST",
            &path,
            Some(r#"{"name":"  "}"#),
            StatusCode::BAD_REQUEST,
            r#"{"error":{"code":"invalid_request","message":"name is required"}}"#,
        )
        .await;
        let (status, body) = call(&app, "POST", &path, Some(r#"{"name":"ghost"}"#)).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(
            body,
            format!(
                r#"{{"error":{{"code":"{route}_failed","message":"unknown MCP server \"ghost\""}}}}"#
            )
        );
        let (status, body) = call(&app, "POST", &path, Some(r#"{"name":"stdio"}"#)).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(
            body,
            format!(
                r#"{{"error":{{"code":"{route}_failed","message":"MCP server \"stdio\" is not an HTTP server; OAuth does not apply"}}}}"#
            )
        );
    }

    // 交互式 OAuth 未迁：500 authorize_failed，文案来自 meow-mcp 的 provider
    let (status, body) = call(
        &app,
        "POST",
        "/plugins/mcp/authorize",
        Some(r#"{"name":"oauth"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        body,
        r#"{"error":{"code":"authorize_failed","message":"MCP OAuth interactive flow is not migrated yet (mcp-oauth.ts): prepare() needs the loopback callback server and CIMD probing"}}"#
    );

    // 解除授权是真实现：清 token 文件
    expect(
        &app,
        "POST",
        "/plugins/mcp/revoke",
        Some(r#"{"name":"oauth"}"#),
        StatusCode::OK,
        r#"{"ok":true,"mcp":{"oauth":{"status":"needs_auth","toolCount":0}}}"#,
    )
    .await;
    let token_file = fixture.home_path(".meowcode/mcp-oauth/oauth.json");
    let stored: Value =
        serde_json::from_str(&std::fs::read_to_string(&token_file).expect("token 文件应存在"))
            .expect("token 文件必须是 JSON");
    assert!(stored.get("tokens").is_none(), "tokens 必须被清掉");
    assert_eq!(stored["clientInformation"]["client_id"], "c");
}

// ---------------------------------------------------------------------------
// /marketplace/mcp/installed
// ---------------------------------------------------------------------------

#[tokio::test]
async fn marketplace_installed_lists_every_mcp_with_source_and_target() {
    let _lock = env_lock().await;
    let fixture = Fixture::new("mcp-installed");
    fixture.put(
        "home/.meowcode/mcp.json",
        r#"{"mcpServers":{"hand-written":{"command":"node","args":["server.js"]},"http-one":{"url":"https://mcp.example.com"},"stopped":{"command":"npx","enabled":false},"demo-mcp":{"command":"x"},"my-mcp":{"command":"npx"},"Bad Id":{"command":"y"},"a..b":{"command":"z"}}}"#,
    );
    // 标记只看文件名（内容不参与 installedMcpList）
    fixture.put(
        "home/.meowcode/.marketplace/mcp-demo-mcp.json",
        r#"{"target":"x"}"#,
    );
    fixture.put(
        "home/.meowcode/.marketplace/manual-mcp-my-mcp.json",
        r#"{"target":"npx"}"#,
    );
    let app = fixture.app();

    expect(
        &app,
        "GET",
        "/marketplace/mcp/installed",
        None,
        StatusCode::OK,
        r#"[{"id":"demo-mcp","enabled":true,"source":"market","target":"x"},{"id":"hand-written","enabled":true,"source":"local","target":"node server.js"},{"id":"http-one","enabled":true,"source":"local","target":"https://mcp.example.com"},{"id":"my-mcp","enabled":true,"source":"manual","target":"npx"},{"id":"stopped","enabled":false,"source":"local","target":"npx"}]"#,
    )
    .await;

    // 坏 mcp.json → sendMarketplaceError 的 500 marketplace_failed
    fixture.put("home/.meowcode/mcp.json", "{bad");
    let (status, body) = call(&app, "GET", "/marketplace/mcp/installed", None).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    let parsed: Value = serde_json::from_str(&body).expect("必须是 JSON");
    assert_eq!(parsed["error"]["code"], "marketplace_failed");
    // message 是 serde 的解析错误（Node 是 V8 原文），只断言非空
    assert!(
        parsed["error"]["message"]
            .as_str()
            .is_some_and(|message| !message.is_empty())
    );
}
