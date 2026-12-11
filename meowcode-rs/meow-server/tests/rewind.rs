//! 回滚路由的契约测试：`meowcode-rs/fixtures/rewind-routes/cases.json`（Node 真服务器录制）。
//!
//! 覆盖三条路由：
//!   POST /session/rewind、GET /session/rewind/undoable、POST /session/rewind/undo。
//!
//! 每条用例从一份全新的临时树开始：`tree` 里是工作区文件与快照目录（索引 / blob / base /
//! 快照 state.json），`session` 造出会话文件与 `sessions/state.json`。每条用例可以有多步
//! 请求（先 dryRun 拿 `planId`，再 apply），响应体比的是 `JSON.stringify(body)` 原文，
//! 键序是契约；最后还比**请求之后的磁盘树**（恢复的文件、journal、rewind 留痕、派生会话、
//! state.json 的切换）。
//!
//! 非确定值按录制脚本的同一规则归一化：
//!  - 临时根 → `<root>`；
//!  - `plan-*` / `rw-*` → `<planId>` / `<rewindId>`；
//!  - UUID → `<derivedId>`，16 位十六进制条目 id / parentId → `<entryId>`；
//!  - 录制前 fixture 里没有的 ISO 时间戳 → `<ts>`；
//!  - 派生会话的文件名 / 路径 → `<derivedSessionFile>` / `<derivedFile>`。
//!
//! 录制：`node scripts/rust-rewind-routes-contract.mjs record`；重新录制后先跑这里。

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode, header};
use http_body_util::BodyExt;
use meow_server::config::Config;
use serde::Deserialize;
use serde_json::Value;
use tower::ServiceExt;

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../fixtures/rewind-routes");
const OWNER: &str = "contract-session";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CaseTable {
    token: String,
    cases: Vec<Case>,
}

#[derive(Deserialize)]
struct Case {
    name: String,
    #[serde(default)]
    tree: BTreeMap<String, String>,
    #[serde(default)]
    session: Option<SessionFixture>,
    steps: Vec<Step>,
    expect: Expectation,
}

#[derive(Deserialize)]
struct Step {
    method: String,
    path: String,
    #[serde(default)]
    body: Option<Value>,
    #[serde(default)]
    anonymous: bool,
    #[serde(default)]
    capture: BTreeMap<String, String>,
}

#[derive(Deserialize)]
struct SessionFixture {
    file: String,
    cwd: String,
    #[serde(default)]
    header: Option<Value>,
    #[serde(default)]
    entries: Vec<Value>,
}

#[derive(Deserialize)]
struct Expectation {
    steps: Vec<StepExpectation>,
    tree: BTreeMap<String, String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StepExpectation {
    status: u16,
    content_type: Option<String>,
    cache_control: Option<String>,
    body_text: String,
}

fn load_table() -> CaseTable {
    let path = Path::new(FIXTURES).join("cases.json");
    let text = std::fs::read_to_string(&path).unwrap_or_else(|error| {
        panic!(
            "{} is missing ({error}): run `node scripts/rust-rewind-routes-contract.mjs record`",
            path.display()
        )
    });
    serde_json::from_str(&text).expect("cases.json must parse")
}

fn temp_root(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "meow-rewind-routes-{}-{}",
        name.replace(['.', '/'], "-"),
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

/// `JSON.stringify(root)` 去掉外层引号：JSON 文本里的临时根是转义形态（Windows 反斜杠）。
fn escaped_root(root: &Path) -> String {
    let quoted = serde_json::to_string(root.to_string_lossy().as_ref()).unwrap_or_default();
    quoted.trim_matches('"').to_owned()
}

fn substitute_value(value: &Value, root: &str) -> Value {
    match value {
        Value::String(text) => Value::String(text.replace("<root>", root)),
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| substitute_value(item, root))
                .collect(),
        ),
        Value::Object(object) => Value::Object(
            object
                .iter()
                .map(|(key, item)| (key.clone(), substitute_value(item, root)))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn materialize(root: &Path, tree: &BTreeMap<String, String>) {
    let escaped = escaped_root(root);
    let raw = root.to_string_lossy();
    for (relative, content) in tree {
        let file = root.join(relative);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        // JSON / JSONL 文件里的占位符要换成 JSON 转义后的根，纯文本工作区文件用原始路径。
        let materialized = if relative.starts_with("sessions/") {
            content.replace("<root>", &escaped)
        } else {
            content.replace("<root>", raw.as_ref())
        };
        std::fs::write(&file, materialized).unwrap();
    }
}

fn materialize_session(root: &Path, session: &SessionFixture) {
    let sessions_dir = root.join("sessions");
    std::fs::create_dir_all(&sessions_dir).unwrap();
    let raw = root.to_string_lossy();
    let file = sessions_dir.join(&session.file);
    let header = session.header.clone().unwrap_or_else(|| {
        serde_json::json!({
            "type": "session",
            "version": 1,
            "id": OWNER,
            "cwd": session.cwd,
            "createdAt": "2026-01-01T00:00:00.000Z",
        })
    });
    let mut lines = vec![substitute_value(&header, &raw).to_string()];
    for entry in &session.entries {
        lines.push(substitute_value(entry, &raw).to_string());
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

fn substitute_body(value: &Value, vars: &BTreeMap<String, String>) -> Value {
    match value {
        Value::String(text) => {
            let mut out = text.clone();
            for (name, replacement) in vars {
                out = out.replace(&format!("<{name}>"), replacement);
            }
            Value::String(out)
        }
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| substitute_body(item, vars))
                .collect(),
        ),
        Value::Object(object) => Value::Object(
            object
                .iter()
                .map(|(key, item)| (key.clone(), substitute_body(item, vars)))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn field_at<'a>(value: &'a Value, path: &str) -> Option<&'a Value> {
    path.split('.')
        .try_fold(value, |current, part| current.get(part))
}

fn capture_vars(
    vars: &mut BTreeMap<String, String>,
    body: &Value,
    capture: &BTreeMap<String, String>,
) {
    for (name, field) in capture {
        if let Some(Value::String(value)) = field_at(body, field) {
            vars.insert(name.clone(), value.clone());
        }
    }
}

// ---- 归一化（与 `scripts/rust-rewind-routes-contract.mjs` 同规则）----

fn is_hex(byte: u8) -> bool {
    byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)
}

fn fixed_iso_set(test_case: &Case) -> HashSet<String> {
    let mut fixed = HashSet::new();
    let mut scan = |text: &str| {
        let bytes = text.as_bytes();
        let mut index = 0;
        while index < bytes.len() {
            if iso_at(bytes, index) {
                fixed.insert(text[index..index + 24].to_owned());
                index += 24;
            } else {
                index += 1;
            }
        }
    };
    for content in test_case.tree.values() {
        scan(content);
    }
    if let Some(session) = &test_case.session {
        if let Some(header) = &session.header {
            scan(&header.to_string());
        }
        for entry in &session.entries {
            scan(&entry.to_string());
        }
    }
    fixed
}

fn iso_at(bytes: &[u8], index: usize) -> bool {
    if index + 24 > bytes.len() {
        return false;
    }
    let slice = &bytes[index..index + 24];
    slice[4] == b'-'
        && slice[7] == b'-'
        && slice[10] == b'T'
        && slice[13] == b':'
        && slice[16] == b':'
        && slice[19] == b'.'
        && slice[23] == b'Z'
        && slice[..4].iter().all(u8::is_ascii_digit)
        && slice[5..7].iter().all(u8::is_ascii_digit)
        && slice[8..10].iter().all(u8::is_ascii_digit)
        && slice[11..13].iter().all(u8::is_ascii_digit)
        && slice[14..16].iter().all(u8::is_ascii_digit)
        && slice[17..19].iter().all(u8::is_ascii_digit)
        && slice[20..23].iter().all(u8::is_ascii_digit)
}

fn uuid_at(bytes: &[u8], index: usize) -> bool {
    if index + 36 > bytes.len() {
        return false;
    }
    const DASHES: [usize; 4] = [8, 13, 18, 23];
    for (offset, byte) in bytes[index..index + 36].iter().enumerate() {
        if DASHES.contains(&offset) {
            if *byte != b'-' {
                return false;
            }
        } else if !is_hex(*byte) {
            return false;
        }
    }
    true
}

/// `plan-<36>-<36>` / `rw-<36>-<36>`：整段替换（前缀前必须是边界）。
fn replace_prefixed_token(text: &str, prefix: &str, placeholder: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut index = 0;
    let mut copied = 0;
    while index < bytes.len() {
        if !text.is_char_boundary(index) {
            index += 1;
            continue;
        }
        if text[index..].starts_with(prefix) {
            let before_ok = index == 0 || {
                let previous = bytes[index - 1];
                !(previous.is_ascii_alphanumeric() || previous == b'_' || previous == b'-')
            };
            if before_ok {
                let mut end = index + prefix.len();
                while end < bytes.len()
                    && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'-')
                {
                    end += 1;
                }
                let after_ok = end == bytes.len() || {
                    let next = bytes[end];
                    !(next.is_ascii_alphanumeric() || next == b'_')
                };
                if after_ok && end > index + prefix.len() {
                    out.push_str(&text[copied..index]);
                    out.push_str(placeholder);
                    copied = end;
                    index = end;
                    continue;
                }
            }
        }
        index += 1;
    }
    out.push_str(&text[copied..]);
    out
}

fn replace_uuids(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut index = 0;
    let mut copied = 0;
    while index < bytes.len() {
        if uuid_at(bytes, index) {
            out.push_str(&text[copied..index]);
            out.push_str("<derivedId>");
            index += 36;
            copied = index;
        } else {
            index += 1;
        }
    }
    out.push_str(&text[copied..]);
    out
}

/// `"id":"<16 hex>"` / `"parentId":"<16 hex>"`。
fn replace_entry_ids(text: &str, key: &str) -> String {
    let needle = format!("\"{key}\":\"");
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find(&needle) {
        out.push_str(&rest[..start + needle.len()]);
        let value = &rest[start + needle.len()..];
        if value.len() >= 16 && value.as_bytes()[..16].iter().all(|byte| is_hex(*byte)) {
            let closing = value.as_bytes().get(16) == Some(&b'"');
            if closing {
                out.push_str("<entryId>");
                rest = &value[16..];
                continue;
            }
        }
        rest = value;
    }
    out.push_str(rest);
    out
}

fn replace_isos(text: &str, fixed: &HashSet<String>) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut index = 0;
    let mut copied = 0;
    while index < bytes.len() {
        if iso_at(bytes, index) && !fixed.contains(&text[index..index + 24]) {
            out.push_str(&text[copied..index]);
            out.push_str("<ts>");
            index += 24;
            copied = index;
        } else {
            index += 1;
        }
    }
    out.push_str(&text[copied..]);
    out
}

fn replace_root(text: &str, root: &Path) -> String {
    let escaped = escaped_root(root);
    let raw = root.to_string_lossy();
    text.replace(&escaped, "<root>")
        .replace(raw.as_ref(), "<root>")
}

fn normalize_text(
    text: &str,
    root: &Path,
    fixed: &HashSet<String>,
    vars: &BTreeMap<String, String>,
) -> String {
    let mut out = text.to_owned();
    if let Some(derived) = vars.get("derivedPath") {
        let escaped = serde_json::to_string(derived)
            .unwrap_or_default()
            .trim_matches('"')
            .to_owned();
        out = out
            .replace(&escaped, "<derivedFile>")
            .replace(derived, "<derivedFile>");
    }
    out = replace_root(&out, root);
    out = replace_prefixed_token(&out, "plan-", "<planId>");
    out = replace_prefixed_token(&out, "rw-", "<rewindId>");
    out = replace_uuids(&out);
    out = replace_entry_ids(&out, "id");
    out = replace_entry_ids(&out, "parentId");
    replace_isos(&out, fixed)
}

fn known_session_files(test_case: &Case) -> HashSet<String> {
    let mut known = HashSet::new();
    if let Some(session) = &test_case.session {
        known.insert(session.file.clone());
    }
    for key in test_case.tree.keys() {
        if let Some(name) = key.strip_prefix("sessions/") {
            if !name.contains('/') && name.ends_with(".jsonl") {
                known.insert(name.to_owned());
            }
        }
    }
    known
}

fn normalize_tree(
    tree: BTreeMap<String, String>,
    root: &Path,
    fixed: &HashSet<String>,
    vars: &BTreeMap<String, String>,
    known: &HashSet<String>,
) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for (key, content) in tree {
        let mut key = normalize_text(&key, root, fixed, vars);
        if let Some(name) = key.strip_prefix("sessions/") {
            if !name.contains('/') && name.ends_with(".jsonl") && !known.contains(name) {
                key = "sessions/<derivedSessionFile>".to_owned();
            }
        }
        out.insert(key, normalize_text(&content, root, fixed, vars));
    }
    out
}

// ---- 磁盘树 ----

fn is_skipped(relative: &str) -> bool {
    if relative == "workspace/.meowcode" || relative.starts_with("workspace/.meowcode/") {
        return true;
    }
    if relative == "sessions/.search" || relative.starts_with("sessions/.search/") {
        return true;
    }
    if relative == "sessions/assets" || relative.starts_with("sessions/assets/") {
        return true;
    }
    if relative == "sessions/side" || relative.starts_with("sessions/side/") {
        return true;
    }
    relative
        .strip_prefix("sessions/")
        .is_some_and(|name| name.starts_with("index.json"))
}

fn walk(dir: &Path, prefix: &str, out: &mut BTreeMap<String, String>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.filter_map(Result::ok) {
        let relative = format!("{prefix}/{}", entry.file_name().to_string_lossy());
        if is_skipped(&relative) {
            continue;
        }
        let path = entry.path();
        if path.is_dir() {
            walk(&path, &relative, out);
        } else if let Ok(bytes) = std::fs::read(&path) {
            out.insert(relative, String::from_utf8_lossy(&bytes).into_owned());
        }
    }
}

fn read_tree(root: &Path) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    walk(&root.join("workspace"), "workspace", &mut out);
    walk(&root.join("sessions"), "sessions", &mut out);
    out
}

// ---- 用例 ----

#[tokio::test]
async fn rewind_routes_match_the_node_recording_byte_for_byte() {
    let table = load_table();
    assert!(!table.cases.is_empty(), "cases.json has no cases");

    // 录制脚本的 env 里不含 MEOWCODE_*：这些开关会影响快照 / 目录，用例之间不能继承。
    unsafe {
        std::env::remove_var("MEOWCODE_REWIND");
        std::env::remove_var("MEOWCODE_REWIND_MAX_MB");
        std::env::remove_var("MEOWCODE_REWIND_KEEP");
    }

    let mut saw_ok = false;
    for case in &table.cases {
        let root = temp_root(&case.name);
        materialize(&root, &case.tree);
        if let Some(session) = &case.session {
            materialize_session(&root, session);
        }
        let app = meow_server::build(&Config {
            token: table.token.clone(),
            port: 0,
            sessions_dir: root.join("sessions"),
            version: "1.6.0".to_owned(),
            workspace: root.join("workspace"),
            home_dir: root.clone(),
        })
        .router;

        let fixed = fixed_iso_set(case);
        let known = known_session_files(case);
        let mut vars = BTreeMap::new();
        let mut failures: Vec<String> = Vec::new();

        for (index, step) in case.steps.iter().enumerate() {
            let expected = &case.expect.steps[index];
            let body = step.body.as_ref().map(|body| substitute_body(body, &vars));
            let (status, headers, text) = call(&app, &table.token, step, body.as_ref()).await;
            saw_ok |= status == StatusCode::OK;

            if status.as_u16() != expected.status {
                failures.push(format!(
                    "step {index}: status {status} != {}",
                    expected.status
                ));
            }
            assert_header(
                &case.name,
                index,
                "content-type",
                &headers,
                header::CONTENT_TYPE,
                expected.content_type.as_deref(),
            );
            assert_header(
                &case.name,
                index,
                "cache-control",
                &headers,
                header::CACHE_CONTROL,
                expected.cache_control.as_deref(),
            );

            let parsed: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
            capture_vars(&mut vars, &parsed, &step.capture);
            if let (
                Some(Value::String(file_path)),
                Some(Value::String(_)),
                Some(Value::String(_)),
            ) = (
                parsed.get("filePath"),
                parsed.get("id"),
                parsed.get("createdAt"),
            ) {
                vars.insert("derivedPath".to_owned(), file_path.clone());
            }

            let actual = normalize_text(&text, &root, &fixed, &vars);
            if actual != expected.body_text {
                failures.push(format!(
                    "step {index}: body drifted\n{}",
                    first_difference(&expected.body_text, &actual)
                ));
            }
        }

        let actual_tree = normalize_tree(read_tree(&root), &root, &fixed, &vars, &known);
        if actual_tree != case.expect.tree {
            failures.push(format!(
                "tree drifted\n{}",
                tree_difference(&case.expect.tree, &actual_tree)
            ));
        }
        let _ = std::fs::remove_dir_all(&root);
        assert!(
            failures.is_empty(),
            "{}:\n  {}",
            case.name,
            failures.join("\n  ")
        );
    }
    assert!(saw_ok, "cases.json has no 200 case");
}

async fn call(
    app: &axum::Router,
    token: &str,
    step: &Step,
    body: Option<&Value>,
) -> (StatusCode, HeaderMap, String) {
    let mut builder = Request::builder()
        .method(step.method.as_str())
        .uri(&step.path);
    if !step.anonymous {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    let bytes = match body {
        Some(body) => {
            builder = builder.header(header::CONTENT_TYPE, "application/json");
            serde_json::to_vec(body).expect("body must serialize")
        }
        None => Vec::new(),
    };
    let response = app
        .clone()
        .oneshot(builder.body(Body::from(bytes)).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        headers,
        String::from_utf8_lossy(&bytes).into_owned(),
    )
}

fn assert_header(
    case: &str,
    index: usize,
    label: &str,
    headers: &HeaderMap,
    name: header::HeaderName,
    expected: Option<&str>,
) {
    let actual = headers.get(&name).and_then(|value| value.to_str().ok());
    assert_eq!(actual, expected, "{case} step {index}: {label}");
}

fn first_difference(expected: &str, actual: &str) -> String {
    let expected_bytes = expected.as_bytes();
    let actual_bytes = actual.as_bytes();
    let shared = expected_bytes.len().min(actual_bytes.len());
    let mut offset = 0;
    while offset < shared && expected_bytes[offset] == actual_bytes[offset] {
        offset += 1;
    }
    let slice = |bytes: &[u8]| {
        let start = offset.saturating_sub(60);
        let end = (offset + 60).min(bytes.len());
        String::from_utf8_lossy(&bytes[start..end]).into_owned()
    };
    format!(
        "first difference at byte {offset} (expected {} bytes, got {} bytes)\n  expected …{}…\n  actual   …{}…",
        expected_bytes.len(),
        actual_bytes.len(),
        slice(expected_bytes),
        slice(actual_bytes)
    )
}

fn tree_difference(
    expected: &BTreeMap<String, String>,
    actual: &BTreeMap<String, String>,
) -> String {
    let keys: std::collections::BTreeSet<&String> = expected.keys().chain(actual.keys()).collect();
    for key in keys {
        let want = expected.get(key);
        let got = actual.get(key);
        if want == got {
            continue;
        }
        return format!("tree {key} differs:\n  expected {want:?}\n  actual   {got:?}");
    }
    String::new()
}
