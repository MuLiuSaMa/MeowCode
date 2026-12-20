//! 契约测试：Rust 旁路的响应必须与 Node 服务端录制的真实响应逐字段相等。
//!
//! - 用例表：`meowcode-rs/fixtures/cases.json`，Node 录制与这里共用同一份；
//! - 录制：`node scripts/rust-contract.mjs record` 把 Node 的响应写到 `meowcode-rs/fixtures/node/`；
//! - 合成会话：`meowcode-rs/fixtures/sessions/`，每个用例复制一份全新的副本。
//!
//! 改了 Node 端的只读路由时：先重新录制，再跑这里。还绿说明两边仍然一致；红了就是漂移，
//! 失败信息会给出第一处不同的 JSON 路径与两边的值。

use std::path::{Path, PathBuf};

use axum::body::Body;
use axum::http::{Request, header};
use http_body_util::BodyExt;
use meow_server::config::Config;
use serde::Deserialize;
use serde_json::{Map, Value};
use tower::ServiceExt;

/// 与 `scripts/rust-contract.mjs` 里的同名常量一致。
const TOKEN: &str = "contract-token";
const SESSIONS_PLACEHOLDER: &str = "<sessions>";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Case {
    name: String,
    method: String,
    path: String,
    #[serde(default)]
    query: Option<Map<String, Value>>,
    #[serde(default)]
    auth: Option<bool>,
    /// 录制前先让 Node 切到这个会话文件（文件名，位于会话目录顶层）。
    /// Rust 侧据此写出等价的 `state.json`——Node 激活会话时写的就是它。
    #[serde(default)]
    switch_to: Option<String>,
    /// 只在 Node 那边有意义的用例：录制留档，Rust 不比对（旁路不接管这类请求）。
    #[serde(default)]
    node_only: bool,
}

#[derive(Deserialize)]
struct Recording {
    status: u16,
    content_type: Option<String>,
    cache_control: Option<String>,
    body: Value,
}

fn fixtures_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("fixtures")
}

fn load_cases() -> Vec<Case> {
    let text = std::fs::read_to_string(fixtures_dir().join("cases.json")).expect(
        "meowcode-rs/fixtures/cases.json is missing: run `node scripts/rust-contract.mjs write`",
    );
    serde_json::from_str(&text).expect("cases.json must parse")
}

fn load_recording(name: &str) -> Recording {
    let path = fixtures_dir().join("node").join(format!("{name}.json"));
    let text = std::fs::read_to_string(&path).unwrap_or_else(|error| {
        panic!(
            "{} is missing ({error}): run `node scripts/rust-contract.mjs record`",
            path.display()
        )
    });
    serde_json::from_str(&text).expect("recording must parse")
}

/// 每个用例一份全新的会话副本：`reindexed` 这类计数只有首次调用的状态才和录制时可比。
fn fresh_sessions(tag: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!("meow-contract-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let sessions = root.join("sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    for entry in std::fs::read_dir(fixtures_dir().join("sessions")).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name();
        if name.to_string_lossy().ends_with(".jsonl") {
            std::fs::copy(entry.path(), sessions.join(name)).unwrap();
        }
    }
    sessions
}

/// `URLSearchParams.toString()`：保留 `A-Z a-z 0-9 - _ . *`，空格写成 `+`，其余按 UTF-8 百分号编码（大写十六进制）。
fn form_urlencode(query: &Map<String, Value>) -> String {
    fn encode(text: &str) -> String {
        let mut out = String::new();
        for byte in text.bytes() {
            match byte {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'*' => {
                    out.push(byte as char)
                }
                b' ' => out.push('+'),
                other => out.push_str(&format!("%{other:02X}")),
            }
        }
        out
    }
    query
        .iter()
        .map(|(key, value)| {
            format!(
                "{}={}",
                encode(key),
                encode(value.as_str().unwrap_or_default())
            )
        })
        .collect::<Vec<_>>()
        .join("&")
}

/// 响应里的绝对路径只在本机有意义：会话目录前缀换成占位符，与录制时的处理一致。
fn normalize_paths(value: &mut Value, sessions_dir: &str) {
    match value {
        Value::String(text) => {
            if let Some(rest) = text.strip_prefix(sessions_dir) {
                *text = format!("{SESSIONS_PLACEHOLDER}{rest}");
            }
        }
        Value::Array(items) => {
            for item in items {
                normalize_paths(item, sessions_dir);
            }
        }
        Value::Object(map) => {
            for item in map.values_mut() {
                normalize_paths(item, sessions_dir);
            }
        }
        _ => {}
    }
}

/// 第一处不同的位置（JSON 路径）与两边的值，用于失败信息。
fn first_difference(
    expected: &Value,
    actual: &Value,
    pointer: &str,
) -> Option<(String, String, String)> {
    match (expected, actual) {
        (Value::Object(left), Value::Object(right)) => {
            for (key, left_value) in left {
                let Some(right_value) = right.get(key) else {
                    return Some((
                        format!("{pointer}/{key}"),
                        summarize(left_value),
                        "<missing>".to_owned(),
                    ));
                };
                if let Some(found) =
                    first_difference(left_value, right_value, &format!("{pointer}/{key}"))
                {
                    return Some(found);
                }
            }
            right
                .keys()
                .find(|key| !left.contains_key(*key))
                .map(|key| {
                    (
                        format!("{pointer}/{key}"),
                        "<missing>".to_owned(),
                        summarize(&right[key]),
                    )
                })
        }
        (Value::Array(left), Value::Array(right)) => {
            if left.len() != right.len() {
                return Some((
                    pointer.to_owned(),
                    format!("{} items", left.len()),
                    format!("{} items", right.len()),
                ));
            }
            left.iter()
                .zip(right)
                .enumerate()
                .find_map(|(index, (l, r))| first_difference(l, r, &format!("{pointer}/{index}")))
        }
        _ if expected == actual => None,
        _ => Some((pointer.to_owned(), summarize(expected), summarize(actual))),
    }
}

fn summarize(value: &Value) -> String {
    let text = value.to_string();
    if text.chars().count() > 240 {
        format!("{}…", text.chars().take(240).collect::<String>())
    } else {
        text
    }
}

async fn run_case(case: &Case) -> Result<(), String> {
    let sessions_dir = fresh_sessions(&case.name);
    if let Some(switch_to) = &case.switch_to {
        // 与 Node 的 rememberActiveSession 等价：把该会话记为「当前会话」
        let state = serde_json::json!({
            "version": 1,
            "lastSessionFile": sessions_dir.join(switch_to),
            "updatedAt": "2026-12-05T00:00:00.000Z",
        });
        std::fs::write(
            sessions_dir.join("state.json"),
            serde_json::to_string(&state).unwrap(),
        )
        .unwrap();
    }
    let app = meow_server::build(&Config {
        token: TOKEN.to_owned(),
        port: 0,
        sessions_dir: sessions_dir.clone(),
        version: meow_protocol::APP_VERSION.to_owned(),
        workspace: sessions_dir.parent().unwrap().join("workspace"),
        home_dir: sessions_dir.parent().unwrap().join("home"),
    });

    let mut uri = case.path.clone();
    if let Some(query) = &case.query {
        let encoded = form_urlencode(query);
        if !encoded.is_empty() {
            uri.push('?');
            uri.push_str(&encoded);
        }
    }
    let mut request = Request::builder()
        .method(case.method.as_str())
        .uri(&uri)
        .header(header::CONTENT_LENGTH, 0);
    if case.auth != Some(false) {
        request = request.header(header::AUTHORIZATION, format!("Bearer {TOKEN}"));
    }
    let request = request.body(Body::empty()).unwrap();
    let response = app.router.oneshot(request).await.unwrap();
    let result = check(&case.name, response, &sessions_dir.to_string_lossy()).await;
    let _ = std::fs::remove_dir_all(sessions_dir.parent().unwrap());
    result
}

async fn check(
    name: &str,
    response: axum::response::Response,
    sessions_dir: &str,
) -> Result<(), String> {
    let recording = load_recording(name);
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
    let body = response.into_body().collect().await.unwrap().to_bytes();
    if status != recording.status {
        return Err(format!(
            "{name}: status {status}, Node recorded {}\n  body: {}",
            recording.status,
            String::from_utf8_lossy(&body)
        ));
    }
    let mut mismatches = Vec::new();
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
    let mut body: Value = if body.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&body).unwrap_or(Value::Null)
    };
    normalize_paths(&mut body, sessions_dir);
    if let Some((pointer, expected, actual)) = first_difference(&recording.body, &body, "") {
        mismatches.push(format!(
            "body at `{pointer}`:\n    Node: {expected}\n    Rust: {actual}"
        ));
    }
    if mismatches.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "{name} differs from the Node recording:\n  {}",
            mismatches.join("\n  ")
        ))
    }
}

#[tokio::test]
async fn responses_match_the_node_server_field_by_field() {
    let cases = load_cases();
    assert!(cases.len() >= 20, "the case table looks truncated");
    let mut failures = Vec::new();
    let mut compared = 0;
    for case in &cases {
        if case.node_only {
            continue;
        }
        compared += 1;
        if let Err(failure) = run_case(case).await {
            failures.push(failure);
        }
    }
    assert!(
        failures.is_empty(),
        "{} of {compared} cases differ:\n{}",
        failures.len(),
        failures.join("\n\n")
    );
}

/// 带 sessionId 但找不到活跃会话：Node `resolveRuntime` 返回 null → 200 空响应。
#[tokio::test]
async fn session_lookup_by_id_returns_empty_when_not_active() {
    let sessions_dir = fresh_sessions("lookup-empty");
    let app = meow_server::build(&Config {
        token: TOKEN.to_owned(),
        port: 0,
        sessions_dir: sessions_dir.clone(),
        version: meow_protocol::APP_VERSION.to_owned(),
        workspace: sessions_dir.parent().unwrap().join("workspace"),
        home_dir: sessions_dir.parent().unwrap().join("home"),
    });
    let response = app
        .router
        .oneshot(
            Request::builder()
                .uri("/session/messages?sessionId=sess-echo")
                .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let _ = std::fs::remove_dir_all(sessions_dir.parent().unwrap());
    assert_eq!(status, 200);
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["messages"], serde_json::json!([]));
    assert_eq!(body["compaction"], Value::Null);
    assert_eq!(body["compactions"], serde_json::json!([]));
}

#[test]
fn form_encoding_matches_url_search_params() {
    let query: Map<String, Value> = serde_json::from_value(serde_json::json!({
        "q": "增量解析 + 100%",
        "workspace": "D:\\beta",
        "limit": "0.9",
    }))
    .unwrap();
    assert_eq!(
        form_urlencode(&query),
        "q=%E5%A2%9E%E9%87%8F%E8%A7%A3%E6%9E%90+%2B+100%25&workspace=D%3A%5Cbeta&limit=0.9",
    );
}

#[test]
fn difference_reporter_points_at_the_first_mismatch() {
    let expected = serde_json::json!({ "a": [1, 2, { "x": 1 }], "b": 2 });
    let actual = serde_json::json!({ "a": [1, 2, { "x": 2 }], "b": 2 });
    assert_eq!(
        first_difference(&expected, &actual, ""),
        Some(("/a/2/x".to_owned(), "1".to_owned(), "2".to_owned())),
    );
    let actual = serde_json::json!({ "a": [1, 2, { "x": 1 }] });
    assert_eq!(
        first_difference(&expected, &actual, ""),
        Some(("/b".to_owned(), "2".to_owned(), "<missing>".to_owned())),
    );
}

/// 占位符替换只动会话目录下的路径，别的字符串原样保留。
#[test]
fn path_normalization_only_rewrites_the_sessions_prefix() {
    let mut value = serde_json::json!({ "filePath": "C:\\tmp\\s\\a.jsonl", "cwd": "C:\\tmp\\other", "note": "prefix C:\\tmp\\s" });
    normalize_paths(&mut value, "C:\\tmp\\s");
    assert_eq!(
        value["filePath"],
        format!("{SESSIONS_PLACEHOLDER}\\a.jsonl")
    );
    assert_eq!(value["cwd"], "C:\\tmp\\other");
    assert_eq!(value["note"], "prefix C:\\tmp\\s");
}
