//! 第二批路由的契约测试：`meowcode-rs/fixtures/routes-batch2/cases.json`（Node 真服务器录制）。
//!
//! 覆盖 8 条路由：
//!   GET /learning/items、POST /learning/skill、POST /learning/clear、
//!   GET /session/plan、GET /session/checkpoints、GET /session/changes、
//!   GET /approval-rules、DELETE /approval-rules。
//!
//! 每条用例都从一份全新的临时树开始：`tree` 是请求前的磁盘树，`session` 造当前会话
//! （会话文件 + state.json）。响应体比的是 `JSON.stringify(body)` 原文，键序是契约；
//! 写路由还比**请求之后的文件树**（学习技能删除 / 重启用 / 回滚、清除两层学习根、
//! 审批规则删一条 / 清空）。
//!
//! 两处非确定值按占位符比对：
//!  - 响应体 / 文件树里的临时根 → `<root>`；
//!  - `journal.jsonl` 的 `id` / `ts`（`randomUUID().slice(0,8)` / `new Date()`）→ `<id>` / `<ts>`。
//!
//! 录制：`node scripts/rust-routes-batch2-contract.mjs record`；
//! 重新录制后先跑这里。
//!
//! `MEOWCODE_SELF_LEARNING` 是进程级 env，用例之间要切换：本文件只有下面一个测试函数，
//! 顺序执行不会与别的用例竞争（其它测试文件是独立进程）。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use axum::body::Body;
use axum::http::{HeaderMap, HeaderName, Request, header};
use http_body_util::BodyExt;
use meow_server::config::Config;
use serde::Deserialize;
use serde_json::{Map, Value};
use tower::ServiceExt;

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../fixtures/routes-batch2");

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CaseTable {
    token: String,
    root_placeholder: String,
    cases: Vec<Case>,
}

#[derive(Deserialize)]
struct Case {
    name: String,
    method: String,
    path: String,
    #[serde(default)]
    query: Option<Map<String, Value>>,
    #[serde(default)]
    body: Option<Value>,
    #[serde(default)]
    anonymous: bool,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    tree: BTreeMap<String, String>,
    #[serde(default)]
    session: Option<SessionFixture>,
    expect: Expectation,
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
struct Expectation {
    status: u16,
    content_type: Option<String>,
    cache_control: Option<String>,
    body_text: String,
    #[serde(default)]
    tree: BTreeMap<String, String>,
}

fn load_table() -> CaseTable {
    let path = Path::new(FIXTURES).join("cases.json");
    let text = std::fs::read_to_string(&path).unwrap_or_else(|error| {
        panic!(
            "{} is missing ({error}): run `node scripts/rust-routes-batch2-contract.mjs record`",
            path.display()
        )
    });
    serde_json::from_str(&text).expect("cases.json must parse")
}

fn temp_root(name: &str) -> PathBuf {
    let root =
        std::env::temp_dir().join(format!("meow-routes-batch2-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

fn materialize(root: &Path, tree: &BTreeMap<String, String>) {
    for (relative, content) in tree {
        let file = root.join(relative);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, content).unwrap();
    }
}

fn with_root(placeholder: &str, root: &Path, text: &str) -> String {
    text.replace(placeholder, &root.to_string_lossy())
}

fn materialize_session(root: &Path, session: &SessionFixture, placeholder: &str) {
    let sessions_dir = root.join("sessions");
    std::fs::create_dir_all(&sessions_dir).unwrap();
    let cwd = with_root(placeholder, root, &session.cwd);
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
    for entry in &session.entries {
        lines.push(entry.to_string());
    }
    std::fs::write(&file, format!("{}\n", lines.join("\n"))).unwrap();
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

/// 只看学习产物与审批规则：Node 启动时可能写别的文件，不属于这 8 条路由的契约。
const TREE_ROOTS: [&str; 4] = [
    ".meowcode/learning",
    "workspace/.meowcode/learning",
    ".meowcode/approvals.json",
    "workspace/.meowcode/approvals.json",
];

fn read_tree(root: &Path) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for scope in TREE_ROOTS {
        let base = root.join(scope);
        if !base.exists() {
            continue;
        }
        if base.is_dir() {
            walk(&base, scope, &mut out);
        } else if let Ok(content) = std::fs::read_to_string(&base) {
            out.insert(scope.to_owned(), content);
        }
    }
    out.into_iter()
        .map(|(key, content)| {
            if key.ends_with("/journal.jsonl") {
                (key, normalize_journal(&content))
            } else {
                (key, content)
            }
        })
        .collect()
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
        } else if let Ok(content) = std::fs::read_to_string(&path) {
            out.insert(relative, content);
        }
    }
}

/// `{"id":"1234abcd",...}` → `{"id":"<id>",...}`（`ts` 同理）。
fn normalize_journal(text: &str) -> String {
    text.split('\n')
        .map(|line| {
            let line = blank_value(line, "\"id\":\"");
            blank_value(&line, "\"ts\":\"")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn blank_value(line: &str, prefix: &str) -> String {
    let Some(start) = line.find(prefix) else {
        return line.to_owned();
    };
    let value_start = start + prefix.len();
    let Some(end) = line[value_start..].find('"') else {
        return line.to_owned();
    };
    let placeholder = if prefix.contains("id") {
        "<id>"
    } else {
        "<ts>"
    };
    format!(
        "{}{}{}",
        &line[..value_start],
        placeholder,
        &line[value_start + end..]
    )
}

/// 响应体里的临时根换成占位符：JSON 里的反斜杠已转义，两种形态都替换。
fn replace_root(text: &str, root: &Path) -> String {
    let root_text = root.to_string_lossy();
    let quoted = serde_json::to_string(root_text.as_ref()).unwrap_or_default();
    let escaped = quoted.trim_matches('"');
    text.replace(escaped, "<root>")
        .replace(root_text.as_ref(), "<root>")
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

fn request_uri(case: &Case, placeholder: &str, root: &Path) -> String {
    let Some(query) = &case.query else {
        return case.path.clone();
    };
    let mut pairs = Vec::new();
    for (key, value) in query {
        let Value::String(value) = value else {
            panic!("{}: query values must be strings", case.name);
        };
        let value = value.replace(placeholder, &root.to_string_lossy());
        pairs.push(format!(
            "{}={}",
            form_urlencode_component(key),
            form_urlencode_component(&value)
        ));
    }
    if pairs.is_empty() {
        case.path.clone()
    } else {
        format!("{}?{}", case.path, pairs.join("&"))
    }
}

fn set_learning_env(case: &Case) {
    let value = case
        .env
        .get("MEOWCODE_SELF_LEARNING")
        .map(String::as_str)
        .unwrap_or("0");
    // 本文件只有一个测试函数，顺序执行；env 是进程级的，没有并发读者。
    unsafe {
        std::env::set_var("MEOWCODE_SELF_LEARNING", value);
    }
}

#[tokio::test]
async fn routes_batch2_matches_the_node_recording_byte_for_byte() {
    let table = load_table();
    assert!(!table.cases.is_empty(), "cases.json has no cases");
    let mut saw_ok = false;

    for case in &table.cases {
        let root = temp_root(&case.name.replace(['.', '/'], "-"));
        let (status, headers, body) = run_case(&table, case, &root).await;
        assert_eq!(status, case.expect.status, "{}: status", case.name);
        saw_ok |= status == 200;
        assert_header(
            &case.name,
            "content-type",
            &headers,
            header::CONTENT_TYPE,
            case.expect.content_type.as_deref(),
        );
        assert_header(
            &case.name,
            "cache-control",
            &headers,
            header::CACHE_CONTROL,
            case.expect.cache_control.as_deref(),
        );
        let actual_body = replace_root(&body, &root);
        assert_body(&case.name, &case.expect.body_text, &actual_body);
        let actual_tree = read_tree(&root);
        let _ = std::fs::remove_dir_all(&root);
        assert_tree(&case.name, &case.expect.tree, &actual_tree);
    }

    assert!(saw_ok, "cases.json has no 200 case");
}

async fn run_case(table: &CaseTable, case: &Case, root: &Path) -> (u16, HeaderMap, String) {
    materialize(root, &case.tree);
    if let Some(session) = &case.session {
        materialize_session(root, session, &table.root_placeholder);
    }
    set_learning_env(case);
    // 单例首次调用时会读 env；逐用例重读一次，等于 Node 那边每个用例一个新进程。
    meow_server::runtime_settings::RuntimeSettings::reseed_from_env();

    let app = meow_server::build(&Config {
        token: table.token.clone(),
        port: 0,
        sessions_dir: root.join("sessions"),
        version: "1.7.0".to_owned(),
        workspace: root.join("workspace"),
        home_dir: root.to_path_buf(),
    })
    .router;

    let uri = request_uri(case, &table.root_placeholder, root);
    let mut request = Request::builder().method(case.method.as_str()).uri(&uri);
    if !case.anonymous {
        request = request.header(header::AUTHORIZATION, format!("Bearer {}", table.token));
    }
    let body = match &case.body {
        Some(value) => {
            request = request.header(header::CONTENT_TYPE, "application/json");
            Body::from(serde_json::to_vec(value).unwrap())
        }
        None => Body::empty(),
    };
    let response = app.oneshot(request.body(body).unwrap()).await.unwrap();
    let status = response.status().as_u16();
    let headers = response.headers().clone();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        headers,
        String::from_utf8_lossy(&bytes).into_owned(),
    )
}

fn assert_header(
    name: &str,
    label: &str,
    headers: &HeaderMap,
    key: HeaderName,
    expected: Option<&str>,
) {
    match expected {
        Some(expected) => {
            let actual = headers
                .get(&key)
                .unwrap_or_else(|| panic!("{name}: missing {label}"))
                .to_str()
                .unwrap();
            assert_eq!(actual, expected, "{name}: {label}");
        }
        None => assert!(headers.get(&key).is_none(), "{name}: unexpected {label}"),
    }
}

fn assert_body(name: &str, expected: &str, actual: &str) {
    if expected == actual {
        return;
    }
    let expected_bytes = expected.as_bytes();
    let actual_bytes = actual.as_bytes();
    let shared = expected_bytes.len().min(actual_bytes.len());
    let offset = expected_bytes
        .iter()
        .zip(actual_bytes)
        .position(|(left, right)| left != right)
        .unwrap_or(shared);
    let window = |bytes: &[u8]| {
        let start = offset.saturating_sub(80);
        let end = (offset + 80).min(bytes.len());
        String::from_utf8_lossy(&bytes[start..end]).into_owned()
    };
    panic!(
        "{name}: body differs at byte {offset} (expected {} bytes, got {})\n  expected …{}…\n  actual   …{}…",
        expected_bytes.len(),
        actual_bytes.len(),
        window(expected_bytes),
        window(actual_bytes),
    );
}

fn assert_tree(name: &str, expected: &BTreeMap<String, String>, actual: &BTreeMap<String, String>) {
    let keys: Vec<&String> = expected.keys().chain(actual.keys()).collect();
    let mut seen = std::collections::BTreeSet::new();
    for key in keys {
        if !seen.insert(key) {
            continue;
        }
        match (expected.get(key), actual.get(key)) {
            (Some(want), Some(got)) if want == got => {}
            (want, got) => panic!(
                "{name}: tree {key} differs\n  expected {}\n  actual   {}",
                want.map(|text| format!("{text:?}"))
                    .unwrap_or_else(|| "<missing>".to_owned()),
                got.map(|text| format!("{text:?}"))
                    .unwrap_or_else(|| "<missing>".to_owned()),
            ),
        }
    }
}
