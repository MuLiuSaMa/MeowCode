//! 磁盘路由的契约测试：Rust 的响应与**请求之后的文件树**必须与 Node 录制的逐字段相等。
//!
//! - 用例表：`meowcode-rs/fixtures/disk/cases.json`（`/memory`、`/memory/file`、`/rules`、`/rules/file`）；
//! - 录制：`node scripts/rust-disk-contract.mjs record` 写到 `meowcode-rs/fixtures/disk/node/`。
//!
//! 只比 HTTP 响应不够：写路径（索引同步、同名去重、保留非条目行、frontmatter 折叠）才是
//! 最容易漂移的地方，而它们只回 `{ success: true }`。所以每个用例结束后还要比一遍文件树。
//!
//! 规则路由还多一层：`cwd` 缺省时 Node 落到 `runtime.current?.cwd`，Rust 靠 `state.json` 推同一个值。
//! `session` 用例就是为此造的——写一个会话文件 + `state.json`，Node 启动时会 restore 它。
//!
//! 改了 Node 端的记忆或规则路由时：先重新录制，再跑这里。还绿说明两边仍然一致；红了就是漂移。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use axum::body::Body;
use axum::http::{Request, header};
use http_body_util::BodyExt;
use meow_server::config::Config;
use serde::Deserialize;
use serde_json::{Map, Value};
use tower::ServiceExt;

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../fixtures/disk");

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
        "meowcode-rs/fixtures/disk/cases.json is missing: run `node scripts/rust-disk-contract.mjs write`",
    );
    serde_json::from_str(&text).expect("cases.json must parse")
}

fn load_recording(name: &str) -> Recording {
    let path = fixtures_dir().join("node").join(format!("{name}.json"));
    let text = std::fs::read_to_string(&path).unwrap_or_else(|error| {
        panic!(
            "{} is missing ({error}): run `node scripts/rust-disk-contract.mjs record`",
            path.display()
        )
    });
    serde_json::from_str(&text).expect("recording must parse")
}

fn temp_root(name: &str) -> PathBuf {
    let root =
        std::env::temp_dir().join(format!("meow-disk-contract-{name}-{}", std::process::id()));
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
/// 只替换字符串——文件读不到时 Node 回的是 `null`，那个区分必须保留下来一起比。
/// 响应里的 `workspace` 是绝对路径，root 每次都不同：同样换成占位符。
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

async fn run_case(table: &CaseTable, case: &Case) -> Result<(), String> {
    let root = temp_root(&case.name);
    materialize(&root, &case.tree);
    if let Some(junction) = &case.junction {
        materialize_junction(&root, junction);
    }
    if let Some(session) = &case.session {
        materialize_session(&root, session, &table.root_placeholder);
    }
    let root_text = root.to_string_lossy().into_owned();

    let app = meow_server::build(&Config {
        token: table.token.clone(),
        port: 0,
        sessions_dir: root.join("sessions"),
        version: meow_protocol::APP_VERSION.to_owned(),
        workspace: root.join("workspace"),
        home_dir: root.clone(),
    });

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

    let response = app
        .router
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
async fn disk_routes_match_the_node_server_field_by_field() {
    let table = load_table();
    assert!(table.cases.len() >= 30, "the case table looks truncated");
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
