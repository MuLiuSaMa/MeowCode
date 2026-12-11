//! `GET /skills` 的契约测试：Rust 的响应必须与 Node 录制的**逐字节**相等。
//!
//! - 用例表：`meowcode-rs/fixtures/skills/cases.json`（40 条）；
//! - 录制：`node scripts/rust-skills-contract.mjs record` 写到 `meowcode-rs/fixtures/skills/node/`。
//!
//! 比的是 `bodyText`——**序列化后的字符串**，不是 JSON 值相等。键序是契约：
//! `{ skills: [{ id, name, description, source, iconUrl? }] }` 里 `iconUrl` 只在有图标时出现，
//! 位置在 `source` 之后。`serde_json` 开了 `preserve_order`，所以这里能直接比字符串。
//!
//! 路由本身还没挂进 `meow_server::build()`（主会话统一挂），所以这里自己搭一个只含
//! `/skills` 的 Router，用与 `build()` 相同的方式构造 `AppState`。
//!
//! 内置技能根两边都从 `MEOWCODE_MARKETPLACE_DIR` 推 `builtinSkillsDir()`，不落到 Node 的
//! `import.meta.url` 回退（那是 Node 的安装布局，Rust 进程无从得知）。
//!
//! 录制是在 Windows 上做的，有两条用例钉住了平台行为，换平台重跑前需要重新录制：
//! `skills.list.same-name-in-one-root-is-first-come-first-served`（依赖目录枚举序）与
//! `skills.icon.missing`（NTFS 大小写不敏感：`ICON.SVG` 会被 `icon.svg` 命中）。
//!
//! 改了 Node 端的技能发现或 `/skills` 时：先重新录制，再跑这里。还绿说明两边仍然一致；红了就是漂移。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, header};
use axum::routing::get;
use http_body_util::BodyExt;
use meow_server::{AppInner, AppState};
use meow_store::SessionCatalog;
use serde::Deserialize;
use serde_json::Value;
use tower::ServiceExt;

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../fixtures/skills");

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
    #[serde(default)]
    query: Option<BTreeMap<String, String>>,
    #[serde(default)]
    tree: BTreeMap<String, String>,
    #[serde(default)]
    dirs: Vec<String>,
    /// 值是十六进制字符串，或 `[字节, 重复次数]`。
    #[serde(default)]
    binaries: BTreeMap<String, BinaryFixture>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum BinaryFixture {
    Hex(String),
    Fill(u8, usize),
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Recording {
    status: u16,
    content_type: Option<String>,
    cache_control: Option<String>,
    /// Node 的 `JSON.stringify(body)` 原文：比的是这个字符串本身。
    body_text: String,
    body: Value,
}

fn fixtures_dir() -> PathBuf {
    Path::new(FIXTURES).to_path_buf()
}

fn load_table() -> CaseTable {
    let text = std::fs::read_to_string(fixtures_dir().join("cases.json")).expect(
        "meowcode-rs/fixtures/skills/cases.json is missing: run `node scripts/rust-skills-contract.mjs write`",
    );
    serde_json::from_str(&text).expect("cases.json must parse")
}

fn load_recording(name: &str) -> Recording {
    let path = fixtures_dir().join("node").join(format!("{name}.json"));
    let text = std::fs::read_to_string(&path).unwrap_or_else(|error| {
        panic!(
            "{} is missing ({error}): run `node scripts/rust-skills-contract.mjs record`",
            path.display()
        )
    });
    serde_json::from_str(&text).expect("recording must parse")
}

fn temp_root(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "meow-skills-contract-{name}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("sessions")).unwrap();
    root
}

fn decode_hex(text: &str) -> Vec<u8> {
    assert!(text.len() % 2 == 0, "hex fixture must have an even length");
    (0..text.len() / 2)
        .map(|index| {
            u8::from_str_radix(&text[index * 2..index * 2 + 2], 16).expect("hex digits only")
        })
        .collect()
}

fn materialize(root: &Path, case: &Case) {
    for relative in &case.dirs {
        std::fs::create_dir_all(root.join(relative)).unwrap();
    }
    for (relative, content) in &case.tree {
        let file = root.join(relative);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, content).unwrap();
    }
    for (relative, fixture) in &case.binaries {
        let file = root.join(relative);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        let bytes = match fixture {
            BinaryFixture::Hex(text) => decode_hex(text),
            BinaryFixture::Fill(byte, count) => vec![*byte; *count],
        };
        std::fs::write(&file, bytes).unwrap();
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
    materialize(&root, case);
    let root_text = root.to_string_lossy().into_owned();

    // 内置技能根：Node 的 `builtinSkillsDir()` 与 Rust 的同名函数读的是同一个变量。
    // 单个 `#[tokio::test]` 里串行跑用例，改写进程级环境变量是安全的。
    unsafe { std::env::set_var("MEOWCODE_MARKETPLACE_DIR", root.join("marketplace")) };

    let state = AppState {
        inner: Arc::new(AppInner {
            token: table.token.clone(),
            version: meow_protocol::APP_VERSION.to_owned(),
            catalog: Arc::new(SessionCatalog::new(root.join("sessions"))),
            events: Arc::new(meow_server::events::EventHub::new()),
            workspace: root.join("workspace"),
            home_dir: root.clone(),
            diagnostics: std::sync::Arc::new(meow_core::diagnostics::TraceRing::new()),
        }),
    };
    let router = Router::new()
        .route("/skills", get(meow_server::routes_skills::skills))
        .with_state(state);

    let mut uri = "/skills".to_owned();
    if let Some(query) = &case.query {
        let encoded = query
            .iter()
            .map(|(key, value)| {
                let value = value.replace(&table.root_placeholder, &root_text);
                format!(
                    "{}={}",
                    form_urlencode_component(key),
                    form_urlencode_component(&value)
                )
            })
            .collect::<Vec<_>>()
            .join("&");
        if !encoded.is_empty() {
            uri.push('?');
            uri.push_str(&encoded);
        }
    }

    let request = Request::builder()
        .method("GET")
        .uri(&uri)
        .header(header::AUTHORIZATION, format!("Bearer {}", table.token))
        .body(Body::empty())
        .unwrap();
    let response = router.oneshot(request).await.unwrap();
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
    let body_text = String::from_utf8_lossy(&bytes).into_owned();
    let _ = std::fs::remove_dir_all(&root);

    let mut mismatches = Vec::new();
    if status != recording.status {
        mismatches.push(format!(
            "status: Node {}, Rust {status}\n  body: {body_text}",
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
    if body_text != recording.body_text {
        // 键序不一致时 JSON 值仍然相等，所以先给出第一处结构差异，再把两边的原文摆出来
        let parsed: Value = serde_json::from_str(&body_text).unwrap_or(Value::Null);
        let structural = first_difference(&recording.body, &parsed, "")
            .map(|(pointer, expected, actual)| {
                format!("body at `{pointer}`:\n    Node: {expected}\n    Rust: {actual}\n  ")
            })
            .unwrap_or_else(|| {
                "body values are equal but the serialized text differs\n  ".to_owned()
            });
        mismatches.push(format!(
            "{structural}bodyText:\n    Node: {}\n    Rust: {body_text}",
            recording.body_text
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
async fn skills_route_matches_the_node_server_byte_for_byte() {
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
