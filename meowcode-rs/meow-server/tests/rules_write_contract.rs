//! 规则写路由的契约测试：`PUT` / `DELETE /rules/file` 的响应、**请求之后的文件树**与
//! **跨进程失效钩子帧**必须与 Node 录制的逐字段相等。
//!
//! - 用例表：`meowcode-rs/fixtures/rules-write/cases.json`；
//! - 录制：`node scripts/rust-rules-write-contract.mjs record` 写到 `fixtures/rules-write/node/`；
//! - 钩子冒烟：`node scripts/rust-rules-write-contract.mjs hook-smoke`（Node 侧收到帧不挂）。
//!
//! 与 `tests/disk_contract.rs` 的分工：那一份守只读规则 + 记忆 + 架构图（53 条磁盘契约），
//! 这一份只守写规则的两条路由。它们多一层 [`meow_server::hooks`] 的跨进程帧——所以这里除了
//! 状态码 / 响应体 / 文件树，还断言**每一帧**：
//!   - 写成功 / 删成功 → 恰好一帧 `{"type":"hook","kind":"instructions_changed"}`；
//!   - 校验失败、边界拒绝、文件不存在 → 一个帧都不发（盘上没变，Node 的缓存不用失效）。
//!
//! 路由由这里自己装（`lib.rs::build` 的 `.route(...)` 由主会话统一加）：这样契约测试不依赖
//! 挂载顺序，同时也就顺带守住了「处理器是 `State<AppState>` 形态」这条约定。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{Request, header};
use axum::routing::put;
use axum::{Router, middleware};
use http_body_util::BodyExt;
use meow_server::{AppInner, AppState, auth, hooks, routes, routes_rules};
use serde::Deserialize;
use serde_json::{Map, Value};
use tower::ServiceExt;

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../fixtures/rules-write");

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
    #[serde(default)]
    query: Option<Map<String, Value>>,
    #[serde(default)]
    body: Option<Value>,
    #[serde(default)]
    tree: BTreeMap<String, String>,
    /// 造一个「当前会话」：会话文件 + state.json。
    #[serde(default)]
    session: Option<SessionFixture>,
    /// 把 `link` 换成指向 `target` 的目录链接（junction / 符号链接）。
    #[serde(default)]
    junction: Option<JunctionFixture>,
    /// 这一条用例应当发出的失效钩子帧的 `kind`（顺序即发出顺序）。
    #[serde(default)]
    expect_hooks: Vec<String>,
}

#[derive(Deserialize)]
struct SessionFixture {
    file: String,
    cwd: String,
}

#[derive(Deserialize)]
struct JunctionFixture {
    link: String,
    target: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Recording {
    status: u16,
    content_type: Option<String>,
    cache_control: Option<String>,
    body: Value,
    tree: BTreeMap<String, String>,
}

fn fixtures_dir() -> PathBuf {
    Path::new(FIXTURES).to_path_buf()
}

fn load_table() -> CaseTable {
    let text = std::fs::read_to_string(fixtures_dir().join("cases.json")).expect(
        "meowcode-rs/fixtures/rules-write/cases.json is missing: run `node scripts/rust-rules-write-contract.mjs write`",
    );
    serde_json::from_str(&text).expect("cases.json must parse")
}

fn load_recording(name: &str) -> Recording {
    let path = fixtures_dir().join("node").join(format!("{name}.json"));
    let text = std::fs::read_to_string(&path).unwrap_or_else(|error| {
        panic!(
            "{} is missing ({error}): run `node scripts/rust-rules-write-contract.mjs record`",
            path.display()
        )
    });
    serde_json::from_str(&text).expect("recording must parse")
}

fn temp_root(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "meow-rules-write-contract-{name}-{}",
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

/// 造一个「当前会话」：会话文件 + state.json，Node 启动时会 restore 它。
fn materialize_session(root: &Path, session: &SessionFixture, placeholder: &str) {
    let sessions_dir = root.join("sessions");
    let cwd = session.cwd.replace(placeholder, &root.to_string_lossy());
    let file = sessions_dir.join(&session.file);
    std::fs::write(
        &file,
        format!(
            "{}\n",
            serde_json::json!({
                "type": "session",
                "version": 1,
                "id": "contract-session",
                "cwd": cwd,
                "createdAt": "2026-01-01T00:00:00.000Z",
            })
        ),
    )
    .unwrap();
    std::fs::write(
        sessions_dir.join("state.json"),
        serde_json::json!({
            "version": 1,
            "lastSessionFile": file,
            "updatedAt": "2026-01-01T00:00:00.000Z",
        })
        .to_string(),
    )
    .unwrap();
}

/// 把 `link` 换成指向 `target` 的目录链接。Windows 用 junction：不需要特权，测试总能真的跑到。
///
/// 路径按组件拼（而不是 `join("workspace/.meowcode/rules")`）：`join` 会保留正斜杠，
/// 交给 `cmd /c mklink` 时会被拆成开关。
fn materialize_junction(root: &Path, junction: &JunctionFixture) {
    let join_parts = |relative: &str| {
        relative
            .split('/')
            .fold(root.to_path_buf(), |acc, part| acc.join(part))
    };
    let link = join_parts(&junction.link);
    let target = join_parts(&junction.target);
    std::fs::create_dir_all(link.parent().unwrap()).unwrap();
    #[cfg(windows)]
    {
        let output = std::process::Command::new("cmd.exe")
            .args(["/d", "/s", "/c", "mklink", "/J"])
            .arg(&link)
            .arg(&target)
            .output()
            .expect("cmd.exe is available on Windows");
        assert!(output.status.success(), "mklink /J failed: {output:?}");
    }
    #[cfg(not(windows))]
    {
        std::os::unix::fs::symlink(&target, &link).unwrap();
    }
}

/// 只看几层 `.meowcode` 与被链接出去的目录：会话目录与 worktrees 不属于磁盘契约。
fn read_tree(root: &Path) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for scope in [
        ".meowcode",
        "workspace/.meowcode",
        "other-workspace/.meowcode",
        "session-workspace/.meowcode",
        "outside-rules",
    ] {
        let base = root.join(scope);
        if !base.is_dir() {
            continue;
        }
        walk(&base, scope, &mut out);
    }
    out
}

fn walk(dir: &Path, prefix: &str, out: &mut BTreeMap<String, String>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.filter_map(Result::ok) {
        let relative = format!("{prefix}/{}", entry.file_name().to_string_lossy());
        let path = entry.path();
        if path.is_dir() {
            walk(&path, &relative, out);
        } else {
            let content = std::fs::read_to_string(&path).unwrap_or_default();
            out.insert(relative, content);
        }
    }
}

/// `mtime` 由文件创建时刻决定，两次运行必然不同：换成占位符再比。
/// 响应里的绝对路径同理（root 每次都不同）。
fn normalize_body(value: &mut Value, root: &str, placeholder: &str) {
    match value {
        Value::Array(items) => items
            .iter_mut()
            .for_each(|item| normalize_body(item, root, placeholder)),
        Value::Object(map) => {
            for (key, item) in map.iter_mut() {
                if key == "mtime" && item.is_string() {
                    *item = Value::String("<mtime>".to_owned());
                } else {
                    normalize_body(item, root, placeholder);
                }
            }
        }
        Value::String(text) => {
            if let Some(rest) = text.strip_prefix(root) {
                *text = format!("{placeholder}{rest}");
            }
        }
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

fn first_difference(
    expected: &Value,
    actual: &Value,
    path: &str,
) -> Option<(String, Value, Value)> {
    match (expected, actual) {
        (Value::Object(left), Value::Object(right)) => {
            for (key, value) in left {
                let child = format!("{path}/{key}");
                match right.get(key) {
                    Some(other) => {
                        if let Some(found) = first_difference(value, other, &child) {
                            return Some(found);
                        }
                    }
                    None => return Some((child, value.clone(), Value::Null)),
                }
            }
            for key in right.keys() {
                if !left.contains_key(key) {
                    return Some((format!("{path}/{key}"), Value::Null, right[key].clone()));
                }
            }
            None
        }
        (Value::Array(left), Value::Array(right)) => {
            if left.len() != right.len() {
                return Some((
                    format!("{path}/length"),
                    Value::from(left.len()),
                    Value::from(right.len()),
                ));
            }
            for (index, (l, r)) in left.iter().zip(right).enumerate() {
                if let Some(found) = first_difference(l, r, &format!("{path}/{index}")) {
                    return Some(found);
                }
            }
            None
        }
        _ if expected == actual => None,
        _ => Some((path.to_owned(), expected.clone(), actual.clone())),
    }
}

/// 自己装路由：`lib.rs::build` 的挂载由主会话统一做，这里只验证处理器本身。
fn router(state: AppState) -> Router {
    Router::new()
        .route(
            "/rules/file",
            put(routes_rules::rules_file_write).delete(routes_rules::rules_file_delete),
        )
        .fallback(routes::not_found)
        .method_not_allowed_fallback(routes::not_found)
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth::require_token,
        ))
        .with_state(state)
}

async fn run_case(
    table: &CaseTable,
    case: &Case,
    frames: &Arc<Mutex<Vec<String>>>,
) -> Result<(), String> {
    let root = temp_root(&case.name);
    materialize(&root, &case.tree);
    if let Some(junction) = &case.junction {
        materialize_junction(&root, junction);
    }
    if let Some(session) = &case.session {
        materialize_session(&root, session, &table.root_placeholder);
    }
    let root_text = root.to_string_lossy().into_owned();

    let state = AppState {
        inner: Arc::new(AppInner {
            token: table.token.clone(),
            version: meow_protocol::APP_VERSION.to_owned(),
            catalog: Arc::new(meow_store::SessionCatalog::new(root.join("sessions"))),
            events: Arc::new(meow_server::events::EventHub::new()),
            workspace: root.join("workspace"),
            home_dir: root.clone(),
            diagnostics: std::sync::Arc::new(meow_core::diagnostics::TraceRing::new()),
        }),
    };

    let mut uri = case.path.clone();
    if let Some(query) = &case.query {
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
        .method(case.method.as_str())
        .uri(&uri)
        .header(header::AUTHORIZATION, format!("Bearer {}", table.token));
    let body = match &case.body {
        Some(value) => {
            let mut value = value.clone();
            substitute(&mut value, &table.root_placeholder, &root_text);
            request = request.header(header::CONTENT_TYPE, "application/json");
            Body::from(serde_json::to_vec(&value).unwrap())
        }
        None => Body::empty(),
    };

    // 这一条用例之前攒下的帧（别的用例的、并发里的）不算数
    frames.lock().unwrap().clear();
    let response = router(state)
        .oneshot(request.body(body).unwrap())
        .await
        .unwrap();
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
    let mut body: Value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    };
    normalize_body(&mut body, &root_text, &table.root_placeholder);
    let tree = read_tree(&root);
    let emitted = frames.lock().unwrap().clone();
    let _ = std::fs::remove_dir_all(&root);

    let mut mismatches = Vec::new();
    if status != recording.status {
        mismatches.push(format!(
            "status: Node {}, Rust {status}\n  body: {body}",
            recording.status
        ));
    }
    if let Some(expected) = &recording.content_type {
        if content_type != *expected {
            mismatches.push(format!(
                "content-type: Node {expected:?}, Rust {content_type:?}"
            ));
        }
    }
    if let Some(expected) = &recording.cache_control {
        if cache_control != *expected {
            mismatches.push(format!(
                "cache-control: Node {expected:?}, Rust {cache_control:?}"
            ));
        }
    }
    if let Some((pointer, expected, actual)) = first_difference(&recording.body, &body, "") {
        mismatches.push(format!(
            "body at `{pointer}`:\n    Node: {expected}\n    Rust: {actual}"
        ));
    }
    if recording.tree != tree {
        // 只报第一处不同的路径：整棵树打出来太长
        let differing = recording
            .tree
            .iter()
            .find(|(path, content)| tree.get(*path) != Some(*content))
            .map(|(path, content)| (path.clone(), Some(content.clone()), tree.get(path).cloned()))
            .or_else(|| {
                tree.iter()
                    .find(|(path, _)| !recording.tree.contains_key(*path))
                    .map(|(path, content)| (path.clone(), None, Some(content.clone())))
            });
        match differing {
            Some((path, expected, actual)) => mismatches.push(format!(
                "tree at `{path}`:\n    Node: {expected:?}\n    Rust: {actual:?}"
            )),
            None => mismatches.push("tree differs".to_owned()),
        }
    }

    // 钩子帧按整行文本比：键序（type 在前）也是协议的一部分
    let expected_frames: Vec<String> = case
        .expect_hooks
        .iter()
        .map(|kind| format!(r#"{{"type":"hook","kind":"{kind}"}}"#))
        .collect();
    if emitted != expected_frames {
        mismatches.push(format!(
            "hook frames:\n    expected: {expected_frames:?}\n    emitted:  {emitted:?}"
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

/// 单个用例函数串行跑：钩子出口是进程级的，并行会互相读到对方的帧。
#[tokio::test]
async fn rules_write_routes_match_the_node_server_field_by_field() {
    let table = load_table();
    assert!(
        table.cases.len() >= 15,
        "the case table looks truncated: {}",
        table.cases.len()
    );

    let frames = Arc::new(Mutex::new(Vec::<String>::new()));
    let collector = Arc::clone(&frames);
    hooks::set_sink(move |line| collector.lock().unwrap().push(line.to_owned()));

    let mut failures = Vec::new();
    for case in &table.cases {
        if let Err(failure) = run_case(&table, case, &frames).await {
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

/// 写路由的处理器是 `State<AppState>` 形态的 `pub async fn`：主会话往 `lib.rs::build` 里
/// 加一行 `.route(...)` 就能挂上，不需要再包一层。
#[test]
fn the_handlers_are_plain_state_handlers() {
    let _ = routes_rules::rules_file_write;
    let _ = routes_rules::rules_file_delete;
}
