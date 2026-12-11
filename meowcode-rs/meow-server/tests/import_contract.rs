//! 导入只读路由的契约测试：Rust 的响应必须与 Node 录制的**序列化字符串**逐字节一致。
//!
//! - 用例表：`meowcode-rs/fixtures/import/cases.json`（`GET /import/sources`、`POST /import/plan`）；
//! - 二进制 fixture（SQLite / zstd）：`meowcode-rs/fixtures/import/bin/`，两边物化同一份字节；
//! - 录制：`node scripts/rust-import-contract.mjs record` 写到 `meowcode-rs/fixtures/import/node/`。
//!
//! 比的是**字符串**而不是 JSON 值：`serde_json` 开了 `preserve_order`，键序就是契约
//! （`{ appId, detected, groups }` / `{ group, name, key? }`），值相等但键序不同照样算漂移。
//!
//! 这两条路由是只读的，所以不像 `disk_contract.rs` 那样还要比请求之后的文件树。
//!
//! 路由还没挂进 `meow_server::build()`（`.route(...)` 由主会话统一加），所以这里自己搭一个
//! 只含这两条路由的 Router，状态用 `AppState` 的公开字段直接构造。

use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, header};
use axum::routing::{get, post};
use http_body_util::BodyExt;
use meow_server::config::Config;
use meow_server::{AppInner, AppState};
use serde::Deserialize;
use serde_json::{Map, Value};
use tower::ServiceExt;

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../fixtures/import");

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CaseTable {
    token: String,
    root_placeholder: String,
    cases: Vec<Case>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Case {
    name: String,
    method: String,
    path: String,
    /// 字符串按原样发（`null` / `[]` 这类非对象 body），对象才做占位符替换后序列化。
    #[serde(default)]
    body: Option<Value>,
    /// 相对路径 → 文本或 `{ file }`（指向 `bin/`）。用 `Map` 是为了保住物化顺序。
    #[serde(default)]
    tree: Map<String, Value>,
    /// `homeDir` 相对 root；缺省就是 root 本身。
    #[serde(default)]
    home_dir: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Recording {
    status: u16,
    content_type: Option<String>,
    cache_control: Option<String>,
    body: Value,
}

fn fixtures_dir() -> PathBuf {
    Path::new(FIXTURES).to_path_buf()
}

fn load_table() -> CaseTable {
    let text = std::fs::read_to_string(fixtures_dir().join("cases.json")).expect(
        "meowcode-rs/fixtures/import/cases.json is missing: run `node scripts/rust-import-contract.mjs write`",
    );
    serde_json::from_str(&text).expect("cases.json must parse")
}

fn load_recording(name: &str) -> Recording {
    let path = fixtures_dir().join("node").join(format!("{name}.json"));
    let text = std::fs::read_to_string(&path).unwrap_or_else(|error| {
        panic!(
            "{} is missing ({error}): run `node scripts/rust-import-contract.mjs record`",
            path.display()
        )
    });
    serde_json::from_str(&text).expect("recording must parse")
}

fn temp_root(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "meow-import-contract-{name}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("sessions")).unwrap();
    root
}

fn materialize(root: &Path, tree: &Map<String, Value>) {
    for (relative, content) in tree {
        let file = root.join(relative);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        match content {
            Value::String(text) => std::fs::write(&file, text).unwrap(),
            Value::Object(map) => {
                let name = map
                    .get("file")
                    .and_then(Value::as_str)
                    .expect("binary fixture must be { file }");
                let bytes = std::fs::read(fixtures_dir().join("bin").join(name))
                    .unwrap_or_else(|error| panic!("bin/{name} is missing: {error}"));
                std::fs::write(&file, bytes).unwrap();
            }
            other => panic!("unsupported tree value: {other}"),
        }
    }
}

/// 两条路由 + 与 `build()` 相同的 body 上限。响应头由 `json_response` 负责，与 `build()` 一致。
fn router(state: AppState) -> Router {
    Router::new()
        .route(
            "/import/sources",
            get(meow_server::routes_import::import_sources),
        )
        .route(
            "/import/plan",
            post(meow_server::routes_import::import_plan),
        )
        .layer(axum::extract::DefaultBodyLimit::max(10 * 1024 * 1024))
        .with_state(state)
}

fn substitute(value: &mut Value, placeholder: &str, root: &str) {
    match value {
        Value::String(text) => {
            if text.contains(placeholder) {
                *text = text.replace(placeholder, root);
            }
        }
        Value::Array(items) => items
            .iter_mut()
            .for_each(|item| substitute(item, placeholder, root)),
        Value::Object(map) => map
            .iter_mut()
            .for_each(|(_, item)| substitute(item, placeholder, root)),
        _ => {}
    }
}

/// 响应里万一带出绝对路径（这两条路由不带），统一换成占位符再比。
fn normalize_body(value: &mut Value, root: &str, placeholder: &str) {
    match value {
        Value::Array(items) => items
            .iter_mut()
            .for_each(|item| normalize_body(item, root, placeholder)),
        Value::Object(map) => map
            .iter_mut()
            .for_each(|(_, item)| normalize_body(item, root, placeholder)),
        Value::String(text) => {
            if let Some(rest) = text.strip_prefix(root) {
                *text = format!("{placeholder}{rest}");
            }
        }
        _ => {}
    }
}

/// 找到第一处不同的位置，给出可读的定位信息。
fn first_difference(expected: &str, actual: &str) -> String {
    let offset = expected
        .char_indices()
        .zip(actual.char_indices())
        .find(|((_, left), (_, right))| left != right)
        .map(|((index, _), _)| index)
        .unwrap_or_else(|| expected.len().min(actual.len()));
    let window = |text: &str| {
        let start = text[..offset]
            .char_indices()
            .rev()
            .nth(40)
            .map_or(0, |(index, _)| index);
        let end = text[offset..]
            .char_indices()
            .nth(40)
            .map_or(text.len(), |(index, _)| offset + index);
        text[start..end].to_owned()
    };
    format!(
        "first difference at byte {offset}\n    Node: …{}…\n    Rust: …{}…",
        window(expected),
        window(actual)
    )
}

async fn run_case(table: &CaseTable, case: &Case) -> Result<(), String> {
    let root = temp_root(&case.name);
    materialize(&root, &case.tree);
    let root_text = root.to_string_lossy().into_owned();
    let home_dir = case
        .home_dir
        .as_ref()
        .map(|relative| root.join(relative))
        .unwrap_or_else(|| root.clone());

    let state = AppState {
        inner: Arc::new(AppInner {
            token: table.token.clone(),
            version: meow_protocol::APP_VERSION.to_owned(),
            catalog: Arc::new(meow_store::SessionCatalog::new(root.join("sessions"))),
            events: Arc::new(meow_server::events::EventHub::new()),
            workspace: root.join("workspace"),
            home_dir,
            diagnostics: std::sync::Arc::new(meow_core::diagnostics::TraceRing::new()),
        }),
    };
    let app = router(state);

    let mut request = Request::builder()
        .method(case.method.as_str())
        .uri(&case.path)
        .header(header::AUTHORIZATION, format!("Bearer {}", table.token));
    let body = match &case.body {
        Some(value) => {
            let mut value = value.clone();
            substitute(&mut value, &table.root_placeholder, &root_text);
            request = request.header(header::CONTENT_TYPE, "application/json");
            // 字符串 body 原样发（`null` / `[]` 这类非对象 body 要能发出去）
            let bytes = match value {
                Value::String(text) => text.into_bytes(),
                other => serde_json::to_vec(&other).unwrap(),
            };
            Body::from(bytes)
        }
        None => Body::empty(),
    };

    let response = app.oneshot(request.body(body).unwrap()).await.unwrap();
    let recording = load_recording(&case.name);

    let status = response.status().as_u16();
    let content_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    let cache_control = response
        .headers()
        .get(header::CACHE_CONTROL)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let mut actual: Value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    };
    normalize_body(&mut actual, &root_text, &table.root_placeholder);
    let _ = std::fs::remove_dir_all(&root);

    // 键序是契约：两边都重新序列化成字符串再比
    let expected_text = serde_json::to_string(&recording.body).unwrap_or_default();
    let actual_text = serde_json::to_string(&actual).unwrap_or_default();

    let mut mismatches = Vec::new();
    if status != recording.status {
        mismatches.push(format!(
            "status: Node {}, Rust {status}\n  body: {actual_text}",
            recording.status
        ));
    }
    if let Some(expected) = &recording.content_type
        && content_type != *expected
    {
        mismatches.push(format!(
            "content-type: Node {expected:?}, Rust {content_type:?}"
        ));
    }
    if let Some(expected) = &recording.cache_control
        && cache_control != *expected
    {
        mismatches.push(format!(
            "cache-control: Node {expected:?}, Rust {cache_control:?}"
        ));
    }
    if expected_text != actual_text {
        mismatches.push(format!(
            "body (serialized):\n    Node: {expected_text}\n    Rust: {actual_text}\n  {}",
            first_difference(&expected_text, &actual_text)
        ));
    }

    if mismatches.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "{} differs from the Node recording:\n  {}",
            case.name,
            mismatches.join("\n  ")
        ))
    }
}

#[tokio::test]
async fn import_routes_match_the_node_server_byte_for_byte() {
    let table = load_table();
    assert!(table.cases.len() >= 40, "the case table looks truncated");
    let mut failures = Vec::new();
    for case in &table.cases {
        if let Err(failure) = run_case(&table, case).await {
            failures.push(failure);
        }
    }
    assert!(
        failures.is_empty(),
        "{} of {} cases differ:\n{}",
        failures.len(),
        table.cases.len(),
        failures.join("\n\n")
    );
}

/// 两条 400 的文案必须逐字一致（`server.ts:3948` / `:3951`）。
#[test]
fn the_two_400_messages_are_verbatim() {
    assert_eq!(
        meow_server::routes_import::APP_ID_MESSAGE,
        "appId must be qoder / qoderintl / workbuddy / workbuddyai / zcode / opencode / dsh / codex"
    );
    assert_eq!(
        meow_server::routes_import::GROUPS_MESSAGE,
        "groups must contain mcp / memory / skills / tasks"
    );
}

/// 顺带钉住 `Config` 的字段形状：契约测试自己构造 `AppState`，但 home / sessions 的口径来自这里。
#[test]
fn config_carries_the_home_and_sessions_directories() {
    let config = Config {
        token: "t".to_owned(),
        port: 0,
        sessions_dir: std::env::temp_dir().join("meow-import-contract-config"),
        version: meow_protocol::APP_VERSION.to_owned(),
        workspace: std::env::temp_dir().join("meow-import-contract-workspace"),
        home_dir: std::env::temp_dir().join("meow-import-contract-home"),
    };
    assert_eq!(config.token, "t");
    assert!(config.home_dir.ends_with("meow-import-contract-home"));
}
