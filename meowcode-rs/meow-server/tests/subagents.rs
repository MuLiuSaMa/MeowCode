//! `/session/subagents/*` 的契约：`GET …/messages`（完整磁盘投影）与
//! `POST …/abort` / `POST …/prompt`（校验与错误分支）。
//!
//! 用例与录制都在 `meowcode-rs/fixtures/subagents/cases.json`
//! （`scripts/rust-subagents-contract.mjs record`，真实 Node 服务端）。每条用例一份全新的
//! 临时树：`seed` 是请求前的文件，响应体比的是 `JSON.stringify(body)` 原文（键序是契约），
//! 请求之后还比 `sessions/state.json`、`sessions/parent.jsonl` 与 `sessions/subagents/**`。
//!
//! 两处非确定值按占位符比对（与录制脚本同一套归一化）：
//!  - 临时根 → `<root>`，JSON 里的 `\\` 统一成正斜杠；
//!  - `queued_prompt_removed` 的 `id` / `timestamp` → `<id>` / `<timestamp>`（本文件不写
//!    这类条目，但归一化与 `session_write` 共用同一份录制格式）。
//!
//! `prompt` 的「可续聊」分支没有录制：Node 会真的起回合（要 provider），Rust 也明确回
//! `400 subagent_prompt_failed`（见 `routes_subagents` 模块文档）。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode, header};
use http_body_util::BodyExt;
use meow_server::build;
use meow_server::config::Config;
use serde::Deserialize;
use serde_json::Value;
use tower::ServiceExt;

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../fixtures/subagents");

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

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
    request: RequestFixture,
    #[serde(default)]
    seed: BTreeMap<String, String>,
    expect: Expectation,
}

#[derive(Deserialize)]
struct RequestFixture {
    method: String,
    path: String,
    #[serde(default)]
    body: Option<Value>,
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
            "{} is missing ({error}): run `node scripts/rust-subagents-contract.mjs record`",
            path.display()
        )
    });
    serde_json::from_str(&text).expect("cases.json must parse")
}

fn temp_root(name: &str) -> PathBuf {
    let suffix = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!(
        "meow-subagents-{name}-{}-{suffix}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

fn materialize(text: &str, root: &Path) -> String {
    text.replace("<root>", &root.to_string_lossy().replace('\\', "/"))
}

fn materialize_tree(root: &Path, seed: &BTreeMap<String, String>) {
    for (relative, content) in seed {
        let target = root.join(relative);
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::write(&target, materialize(content, root)).unwrap();
    }
}

/// 与录制脚本 `normalizeText` 同一套：临时根三种形态 → `<root>`，JSON 的 `\\` → `/`。
fn normalize_text(text: &str, root: &Path) -> String {
    let root_text = root.to_string_lossy();
    let quoted = serde_json::to_string(root_text.as_ref()).unwrap_or_default();
    let json_root = quoted.trim_matches('"');
    let forward = root_text.replace('\\', "/");
    let mut out = text.replace(json_root, "<root>");
    out = out.replace(&forward, "<root>");
    out = out.replace(root_text.as_ref(), "<root>");
    out.replace("\\\\", "/")
}

fn replace_field(line: &str, key: &str, placeholder: &str) -> String {
    let needle = format!("\"{key}\":\"");
    let Some(start) = line.find(&needle) else {
        return line.to_owned();
    };
    let value_start = start + needle.len();
    let Some(end) = line[value_start..].find('"') else {
        return line.to_owned();
    };
    format!(
        "{}{}{}",
        &line[..value_start],
        placeholder,
        &line[value_start + end..]
    )
}

fn normalize_removal_line(line: &str) -> String {
    if !line.contains("\"type\":\"queued_prompt_removed\"") {
        return line.to_owned();
    }
    let line = replace_field(line, "id", "<id>");
    replace_field(&line, "timestamp", "<timestamp>")
}

fn normalize_tree_text(text: &str, root: &Path) -> String {
    normalize_text(text, root)
        .split('\n')
        .map(normalize_removal_line)
        .collect::<Vec<_>>()
        .join("\n")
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

fn read_tree(root: &Path) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for relative in ["sessions/state.json", "sessions/parent.jsonl"] {
        if let Ok(content) = std::fs::read_to_string(root.join(relative)) {
            out.insert(relative.to_owned(), content);
        }
    }
    walk(
        &root.join("sessions").join("subagents"),
        "sessions/subagents",
        &mut out,
    );
    out.into_iter()
        .map(|(key, content)| (key, normalize_tree_text(&content, root)))
        .collect()
}

async fn run_case(table: &CaseTable, case: &Case, root: &Path) -> (StatusCode, HeaderMap, String) {
    materialize_tree(root, &case.seed);

    let app = build(&Config {
        token: table.token.clone(),
        port: 0,
        sessions_dir: root.join("sessions"),
        version: "1.6.0".to_owned(),
        workspace: root.join("workspace"),
        home_dir: root.to_path_buf(),
    });
    let body = match &case.request.body {
        Some(value) => serde_json::to_vec(value).expect("body serializes"),
        None => Vec::new(),
    };
    let mut builder = Request::builder()
        .method(case.request.method.as_str())
        .uri(&case.request.path)
        .header(header::AUTHORIZATION, format!("Bearer {}", table.token));
    if case.request.body.is_some() {
        builder = builder.header(header::CONTENT_TYPE, "application/json");
    }
    let response = app
        .router
        .clone()
        .oneshot(builder.body(Body::from(body)).unwrap())
        .await
        .expect("router responds");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("body collects")
        .to_bytes();
    (
        status,
        headers,
        String::from_utf8_lossy(&bytes).into_owned(),
    )
}

fn assert_header(name: &str, headers: &HeaderMap, key: header::HeaderName, expected: Option<&str>) {
    let actual = headers.get(&key).and_then(|value| value.to_str().ok());
    assert_eq!(actual, expected, "{name}: {key} header");
}

fn assert_tree(name: &str, expected: &BTreeMap<String, String>, actual: &BTreeMap<String, String>) {
    if expected == actual {
        return;
    }
    let keys: std::collections::BTreeSet<&String> = expected.keys().chain(actual.keys()).collect();
    for key in keys {
        match (expected.get(key), actual.get(key)) {
            (Some(want), Some(got)) if want == got => {}
            (Some(want), Some(got)) => {
                panic!("{name}: file {key} drifted\n  Node: {want:?}\n  Rust: {got:?}")
            }
            (Some(want), None) => {
                panic!("{name}: file {key} missing on the Rust side\n  Node: {want:?}")
            }
            (None, Some(got)) => {
                panic!("{name}: unexpected file {key} on the Rust side\n  Rust: {got:?}")
            }
            (None, None) => {}
        }
    }
}

fn covered(name: &str) -> bool {
    ["messages.", "abort.", "prompt."]
        .iter()
        .any(|prefix| name.starts_with(prefix))
}

#[tokio::test]
async fn subagent_routes_match_the_node_recording_byte_for_byte() {
    let table = load_table();
    assert_eq!(table.root_placeholder, "<root>");
    let mut saw_ok = false;
    let mut saw_conflict = false;
    let mut covered_cases = 0usize;

    for case in table.cases.iter().filter(|case| covered(&case.name)) {
        covered_cases += 1;
        let root = temp_root(&case.name.replace('.', "-"));
        let (status, headers, body) = run_case(&table, case, &root).await;
        assert_eq!(status.as_u16(), case.expect.status, "{}: status", case.name);
        saw_ok |= status == StatusCode::OK;
        saw_conflict |= status == StatusCode::CONFLICT;
        assert_header(
            &case.name,
            &headers,
            header::CONTENT_TYPE,
            case.expect.content_type.as_deref(),
        );
        assert_header(
            &case.name,
            &headers,
            header::CACHE_CONTROL,
            case.expect.cache_control.as_deref(),
        );
        let actual_body = normalize_text(&body, &root);
        assert_eq!(
            actual_body, case.expect.body_text,
            "{}: response body drifted",
            case.name
        );
        let actual_tree = read_tree(&root);
        let _ = std::fs::remove_dir_all(&root);
        assert_tree(&case.name, &case.expect.tree, &actual_tree);
    }

    assert!(
        covered_cases >= 15,
        "cases.json covers too few subagent routes"
    );
    assert!(saw_ok, "cases.json has no 200 case");
    assert!(saw_conflict, "cases.json has no 409 case");
}
