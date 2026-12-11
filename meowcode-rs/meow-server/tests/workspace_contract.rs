//! 工作区文件路由的契约：`GET /workspace/dir|file|raw` 必须与 Node 录制的状态码、响应头、
//! 响应体长度与（≤64KiB 时的）响应体文本逐项相等。
//!
//! - 用例表：`meowcode-rs/fixtures/workspace/cases.json`（`base` 树 + 每用例增量树）；
//! - 录制：`node scripts/rust-workspace-contract.mjs record`。
//!
//! 录制器按 latin1 落盘（让二进制用例的字节原样进文件），这里用同一口径物化；
//! `big` 用例的大文件由两边各自生成，不进 fixture。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use axum::body::Body;
use axum::http::{Request, header};
use http_body_util::BodyExt;
use meow_server::config::Config;
use serde::Deserialize;
use tower::ServiceExt;

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../fixtures/workspace");

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CaseTable {
    token: String,
    root_placeholder: String,
    base: BTreeMap<String, String>,
    cases: Vec<Case>,
}

#[derive(Deserialize)]
struct Case {
    name: String,
    #[serde(default)]
    tree: BTreeMap<String, String>,
    #[serde(default)]
    big: bool,
    request: CaseRequest,
}

#[derive(Deserialize)]
struct CaseRequest {
    pathname: String,
    #[serde(default)]
    query: Vec<(String, String)>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Recording {
    status: u16,
    headers: BTreeMap<String, Option<String>>,
    body_length: usize,
    #[serde(default)]
    body_text: Option<String>,
}

fn fixtures_dir() -> PathBuf {
    Path::new(FIXTURES).to_path_buf()
}

fn temp_root(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "meow-workspace-contract-{name}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("sessions")).unwrap();
    root
}

/// `Buffer.from(text, "latin1")`：每个字符取低 8 位。
fn latin1_bytes(text: &str) -> Vec<u8> {
    text.chars()
        .map(|character| (character as u32 & 0xff) as u8)
        .collect()
}

fn materialize(root: &Path, tree: &BTreeMap<String, String>, placeholder: &str) {
    let root_posix = root.to_string_lossy().replace('\\', "/");
    for (relative, content) in tree {
        let file = relative
            .split('/')
            .fold(root.to_path_buf(), |path, part| path.join(part));
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        let text = content.replace(placeholder, &root_posix);
        std::fs::write(&file, latin1_bytes(&text)).unwrap();
    }
}

fn materialize_big(root: &Path) {
    let ws = root.join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join("exact-1mb.txt"), "a".repeat(1_000_000)).unwrap();
    std::fs::write(ws.join("over-1mb.txt"), "a".repeat(1_000_001)).unwrap();
    std::fs::write(ws.join("exact-20mb.bin"), "b".repeat(20_000_000)).unwrap();
    std::fs::write(ws.join("over-20mb.bin"), "b".repeat(20_000_001)).unwrap();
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

#[tokio::test]
async fn workspace_file_routes_match_the_node_server() {
    let table: CaseTable = serde_json::from_str(
        &std::fs::read_to_string(fixtures_dir().join("cases.json"))
            .expect("fixtures/workspace/cases.json 缺失：先跑 write"),
    )
    .expect("cases.json 必须能解析");

    let mut mismatches = Vec::new();
    for case in &table.cases {
        let root = temp_root(&case.name);
        materialize(&root, &table.base, &table.root_placeholder);
        materialize(&root, &case.tree, &table.root_placeholder);
        if case.big {
            materialize_big(&root);
        }

        let app = meow_server::build(&Config {
            token: table.token.clone(),
            port: 0,
            sessions_dir: root.join("sessions"),
            version: "1.6.0".to_owned(),
            workspace: root.join("ws"),
            home_dir: root.clone(),
        })
        .router;

        let root_posix = root.to_string_lossy().replace('\\', "/");
        let query = case
            .request
            .query
            .iter()
            .map(|(key, value)| {
                // 查询值里的 `<root>` 要换成当前用例的临时根（绝对路径用例）
                let value = value.replace(&table.root_placeholder, &root_posix);
                format!(
                    "{}={}",
                    form_urlencode_component(key),
                    form_urlencode_component(&value)
                )
            })
            .collect::<Vec<_>>()
            .join("&");
        let uri = if query.is_empty() {
            case.request.pathname.clone()
        } else {
            format!("{}?{query}", case.request.pathname)
        };
        let response = app
            .oneshot(
                Request::builder()
                    .uri(&uri)
                    .header(header::AUTHORIZATION, format!("Bearer {}", table.token))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();

        let status = response.status().as_u16();
        let content_type = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let cache_control = response
            .headers()
            .get(header::CACHE_CONTROL)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();

        let recording_path = fixtures_dir()
            .join("node")
            .join(format!("{}.json", case.name));
        let recording: Recording =
            serde_json::from_str(&std::fs::read_to_string(&recording_path).unwrap_or_else(
                |error| panic!("{} 缺失（{error}）：先跑 record", recording_path.display()),
            ))
            .expect("录制必须能解析");

        let mut problems = Vec::new();
        if status != recording.status {
            problems.push(format!("status Node {} / Rust {status}", recording.status));
        }
        for (name, actual) in [
            ("content-type", &content_type),
            ("cache-control", &cache_control),
        ] {
            let expected = recording.headers.get(name).cloned().flatten();
            if *actual != expected {
                problems.push(format!("{name} Node {expected:?} / Rust {actual:?}"));
            }
        }
        if bytes.len() != recording.body_length {
            problems.push(format!(
                "body length Node {} / Rust {}",
                recording.body_length,
                bytes.len()
            ));
        }
        if let Some(expected) = &recording.body_text {
            let actual = String::from_utf8_lossy(&bytes);
            if actual != *expected {
                problems.push(format!("body\n    Node: {expected}\n    Rust: {actual}"));
            }
        }
        if !problems.is_empty() {
            mismatches.push(format!("{}\n  {}", case.name, problems.join("\n  ")));
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    assert!(
        mismatches.is_empty(),
        "{} / {} 条 workspace 用例与 Node 录制不一致：\n{}",
        mismatches.len(),
        table.cases.len(),
        mismatches.join("\n")
    );
}
