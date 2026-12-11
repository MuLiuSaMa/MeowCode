//! 架构图写路由的契约测试：Rust 的响应与**每一步之后的文件树**必须与 Node 录制的逐字节相等。
//!
//! - 用例表：`meowcode-rs/fixtures/harness/cases.json`（`GET`/`PUT /harness`、
//!   `POST /harness/create`、`POST /harness/rename`）；
//! - 录制：`node scripts/rust-harness-contract.mjs record` 写到 `meowcode-rs/fixtures/harness/node/`；
//! - 内置常量：`node scripts/rust-harness-contract.mjs export`（种子图 / 角色注册表 / 档位提示词）。
//!
//! 两条与 `disk_contract.rs` 不同的纪律：
//! 1. **键序是契约**：比的是序列化后的字符串，不是 JSON 值相等。落盘文件与响应体都由
//!    `harness_document::node_json`（`JSON.stringify` 的复刻）产出，serde_json 的序列化器
//!    会在 `40.0` / `1e21` 上分叉，所以这里不用它做比较基准；
//! 2. **一个用例可以有多步**（PUT 之后 GET 读回、删除之后同名 create）：每一步各录一份文件树。
//!
//! `lib.rs::build` 还没有挂这四条路由（`.route(...)` 由主会话统一加），所以这里自己搭一个
//! 同构的 Router：同样的鉴权中间件、同样的 404 兜底，外加已经落地的 list / delete。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, header};
use axum::middleware;
use axum::routing::{delete, get, post};
use http_body_util::BodyExt;
use meow_server::config::Config;
use meow_server::events::EventHub;
use meow_server::{AppInner, AppState, auth, routes, routes_harness};
use meow_store::SessionCatalog;
use serde::Deserialize;
use serde_json::{Map, Value};
use tower::ServiceExt;

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../fixtures/harness");

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CaseTable {
    token: String,
    root_placeholder: String,
    ts_placeholder: String,
    cases: Vec<Case>,
}

#[derive(Deserialize)]
struct Case {
    name: String,
    #[serde(default)]
    tree: BTreeMap<String, String>,
    /// 造一个「当前会话」：会话文件（可带 `session_settings` 条目）+ state.json。
    #[serde(default)]
    session: Option<SessionFixture>,
    steps: Vec<Step>,
}

#[derive(Deserialize)]
struct Step {
    method: String,
    path: String,
    #[serde(default)]
    query: Option<Map<String, Value>>,
    #[serde(default)]
    body: Option<Value>,
}

#[derive(Deserialize)]
struct SessionFixture {
    file: String,
    cwd: String,
    #[serde(default)]
    entries: Vec<Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RecordedStep {
    status: u16,
    content_type: Option<String>,
    cache_control: Option<String>,
    body: Value,
    tree: BTreeMap<String, String>,
}

#[derive(Deserialize)]
struct Recording {
    steps: Vec<RecordedStep>,
}

fn fixtures_dir() -> PathBuf {
    Path::new(FIXTURES).to_path_buf()
}

fn load_table() -> CaseTable {
    let text = std::fs::read_to_string(fixtures_dir().join("cases.json")).expect(
        "meowcode-rs/fixtures/harness/cases.json is missing: run `node scripts/rust-harness-contract.mjs write`",
    );
    serde_json::from_str(&text).expect("cases.json must parse")
}

fn load_recording(name: &str) -> Recording {
    let path = fixtures_dir().join("node").join(format!("{name}.json"));
    let text = std::fs::read_to_string(&path).unwrap_or_else(|error| {
        panic!(
            "{} is missing ({error}): run `node scripts/rust-harness-contract.mjs record`",
            path.display()
        )
    });
    serde_json::from_str(&text).expect("recording must parse")
}

fn temp_root(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "meow-harness-contract-{name}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("sessions")).unwrap();
    root
}

fn materialize(root: &Path, tree: &BTreeMap<String, String>) {
    for (relative, content) in tree {
        let file = root.join(relative);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, content).unwrap();
    }
}

/// 造一个「当前会话」：会话文件（可带 `session_settings` 条目）+ state.json，Node 启动时会 restore 它。
fn materialize_session(root: &Path, session: &SessionFixture, placeholder: &str) {
    let sessions_dir = root.join("sessions");
    let cwd = session.cwd.replace(placeholder, &root.to_string_lossy());
    let file = sessions_dir.join(&session.file);
    let mut lines = vec![
        serde_json::json!({
            "type": "session",
            "version": 1,
            "id": "contract-session",
            "cwd": cwd,
            "createdAt": "2026-01-01T00:00:00.000Z",
        })
        .to_string(),
    ];
    lines.extend(session.entries.iter().map(Value::to_string));
    std::fs::write(&file, format!("{}\n", lines.join("\n"))).unwrap();
    std::fs::write(
        sessions_dir.join("state.json"),
        serde_json::json!({
            "version": 1,
            "lastSessionFile": file.to_string_lossy(),
            "updatedAt": "2026-01-01T00:00:00.000Z",
        })
        .to_string(),
    )
    .unwrap();
}

/// 只看几层 `.meowcode`：会话目录与 worktrees 不属于磁盘契约。
fn read_tree(root: &Path, ts: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for scope in [
        ".meowcode",
        "workspace/.meowcode",
        "fresh/.meowcode",
        "session-workspace/.meowcode",
    ] {
        let base = root.join(scope);
        if !base.is_dir() {
            continue;
        }
        walk(&base, scope, &mut out, ts);
    }
    out
}

fn walk(dir: &Path, prefix: &str, out: &mut BTreeMap<String, String>, ts: &str) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.filter_map(Result::ok) {
        let relative = format!("{prefix}/{}", entry.file_name().to_string_lossy());
        let path = entry.path();
        if path.is_dir() {
            walk(&path, &relative, out, ts);
        } else {
            let content = std::fs::read_to_string(&path).unwrap_or_default();
            out.insert(relative, replace_iso(&content, ts));
        }
    }
}

/// `\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\.\d{3}Z`（`new Date().toISOString()` 的形状）。
fn is_iso_at(bytes: &[u8], start: usize) -> bool {
    if start + 24 > bytes.len() {
        return false;
    }
    let window = &bytes[start..start + 24];
    let digits = |range: std::ops::Range<usize>| {
        range
            .into_iter()
            .all(|index| window[index].is_ascii_digit())
    };
    digits(0..4)
        && window[4] == b'-'
        && digits(5..7)
        && window[7] == b'-'
        && digits(8..10)
        && window[10] == b'T'
        && digits(11..13)
        && window[13] == b':'
        && digits(14..16)
        && window[16] == b':'
        && digits(17..19)
        && window[19] == b'.'
        && digits(20..23)
        && window[23] == b'Z'
}

/// 落盘时刻每次运行都不同：和录制脚本一样换成占位符（先换 root，再换时间戳）。
fn replace_iso(text: &str, placeholder: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut index = 0;
    while index < bytes.len() {
        if is_iso_at(bytes, index) {
            out.push_str(placeholder);
            index += 24;
        } else {
            let character = text[index..].chars().next().unwrap_or('\u{FFFD}');
            out.push(character);
            index += character.len_utf8();
        }
    }
    out
}

fn normalize_text(text: &str, root: &str, placeholder: &str, ts: &str) -> String {
    replace_iso(&text.replace(root, placeholder), ts)
}

fn normalize_body(value: &mut Value, root: &str, placeholder: &str, ts: &str) {
    match value {
        Value::Array(items) => items
            .iter_mut()
            .for_each(|item| normalize_body(item, root, placeholder, ts)),
        Value::Object(map) => map
            .iter_mut()
            .for_each(|(_, item)| normalize_body(item, root, placeholder, ts)),
        Value::String(text) => *text = normalize_text(text, root, placeholder, ts),
        _ => {}
    }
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

/// `new URLSearchParams(obj)` 的编码：空格变 `+`，其余非 `A-Za-z0-9*-._` 百分号编码。
fn form_urlencode_component(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'*' | b'-' | b'.' | b'_' => {
                out.push(*byte as char);
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// 与 `lib.rs::build` 同构的 Router：鉴权中间件、404 兜底，外加这四条写路由。
fn app(config: &Config) -> Router {
    let state = AppState {
        inner: Arc::new(AppInner {
            token: config.token.clone(),
            version: config.version.clone(),
            catalog: Arc::new(SessionCatalog::new(&config.sessions_dir)),
            events: Arc::new(EventHub::new()),
            workspace: config.workspace.clone(),
            home_dir: config.home_dir.clone(),
            diagnostics: std::sync::Arc::new(meow_core::diagnostics::TraceRing::new()),
        }),
    };
    Router::new()
        .route(
            "/harness",
            get(routes_harness::harness_get).put(routes_harness::harness_put),
        )
        .route("/harness/create", post(routes_harness::harness_create))
        .route("/harness/rename", post(routes_harness::harness_rename))
        // 已经落地的两条只读 / 删除路由也挂上：多步用例要用
        .route("/harness/list", get(routes::harness_list))
        .route(
            "/harness/architecture",
            delete(routes::harness_architecture_delete),
        )
        .fallback(routes::not_found)
        .method_not_allowed_fallback(routes::not_found)
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth::require_token,
        ))
        .with_state(state)
}

async fn run_case(table: &CaseTable, case: &Case) -> Result<(), String> {
    let root = temp_root(&case.name);
    materialize(&root, &case.tree);
    if let Some(session) = &case.session {
        materialize_session(&root, session, &table.root_placeholder);
    }
    let root_text = root.to_string_lossy().into_owned();

    let app = app(&Config {
        token: table.token.clone(),
        port: 0,
        sessions_dir: root.join("sessions"),
        version: meow_protocol::APP_VERSION.to_owned(),
        workspace: root.join("workspace"),
        home_dir: root.clone(),
    });

    let recording = load_recording(&case.name);
    if recording.steps.len() != case.steps.len() {
        return Err(format!(
            "{}: recording has {} steps, the case table has {}: re-run `node scripts/rust-harness-contract.mjs record`",
            case.name,
            recording.steps.len(),
            case.steps.len()
        ));
    }

    let mut mismatches = Vec::new();
    for (index, (step, expected)) in case.steps.iter().zip(&recording.steps).enumerate() {
        let mut uri = step.path.clone();
        if let Some(query) = &step.query {
            let encoded = query
                .iter()
                .map(|(key, value)| {
                    let mut value = value.clone();
                    substitute(&mut value, &table.root_placeholder, &root_text);
                    let text = match value {
                        Value::String(text) => text,
                        other => other.to_string(),
                    };
                    format!(
                        "{}={}",
                        form_urlencode_component(key),
                        form_urlencode_component(&text)
                    )
                })
                .collect::<Vec<_>>()
                .join("&");
            if !encoded.is_empty() {
                uri.push('?');
                uri.push_str(&encoded);
            }
        }

        let mut request = Request::builder()
            .method(step.method.as_str())
            .uri(&uri)
            .header(header::AUTHORIZATION, format!("Bearer {}", table.token));
        let body = match &step.body {
            Some(value) => {
                let mut value = value.clone();
                substitute(&mut value, &table.root_placeholder, &root_text);
                request = request.header(header::CONTENT_TYPE, "application/json");
                Body::from(serde_json::to_vec(&value).unwrap())
            }
            None => Body::empty(),
        };

        let response = app
            .clone()
            .oneshot(request.body(body).unwrap())
            .await
            .unwrap();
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
        let mut body: Value = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap_or(Value::Null)
        };
        normalize_body(
            &mut body,
            &root_text,
            &table.root_placeholder,
            &table.ts_placeholder,
        );
        let tree = read_tree(&root, &table.ts_placeholder);

        if status != expected.status {
            mismatches.push(format!(
                "step {index} status: Node {}, Rust {status}\n  body: {body}",
                expected.status
            ));
        }
        if let Some(value) = &expected.content_type
            && content_type != *value
        {
            mismatches.push(format!(
                "step {index} content-type: Node {value:?}, Rust {content_type:?}"
            ));
        }
        if let Some(value) = &expected.cache_control
            && cache_control != *value
        {
            mismatches.push(format!(
                "step {index} cache-control: Node {value:?}, Rust {cache_control:?}"
            ));
        }
        // 键序是契约：比序列化后的字符串，不比 JSON 值相等
        let expected_text = serde_json::to_string(&expected.body).unwrap_or_default();
        let actual_text = serde_json::to_string(&body).unwrap_or_default();
        if expected_text != actual_text {
            mismatches.push(format!(
                "step {index} body:\n    Node: {expected_text}\n    Rust: {actual_text}"
            ));
        }
        if expected.tree != tree {
            // 只报第一处不同的路径：整棵树打出来太长
            let differing = expected
                .tree
                .iter()
                .find(|(path, content)| tree.get(*path) != Some(*content))
                .map(|(path, content)| {
                    (path.clone(), Some(content.clone()), tree.get(path).cloned())
                })
                .or_else(|| {
                    tree.iter()
                        .find(|(path, _)| !expected.tree.contains_key(*path))
                        .map(|(path, content)| (path.clone(), None, Some(content.clone())))
                });
            match differing {
                Some((path, node, rust)) => mismatches.push(format!(
                    "step {index} tree at `{path}`:\n    Node: {node:?}\n    Rust: {rust:?}"
                )),
                None => mismatches.push(format!("step {index} tree differs")),
            }
        }
    }

    let _ = std::fs::remove_dir_all(&root);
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
async fn harness_write_routes_match_the_node_server_byte_for_byte() {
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
