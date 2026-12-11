//! 资源路由的契约测试：`GET /session/asset` 与 `GET /workspace/stream` 必须与 Node 录制的
//! **状态码、响应头与响应体字节**逐项相等。
//!
//! - 用例表：`meowcode-rs/fixtures/assets/cases.json`（`base` 树 + 每用例的增量树）；
//! - 录制：`node scripts/rust-assets-contract.mjs record` 写到 `meowcode-rs/fixtures/assets/node/`。
//!
//! 这里比的是字节而不是 JSON：两条路由都会回二进制（图片 / 视频分段），且 Range 的语义
//! （`bytes=-5` 是 `0-5` 不是尾部 5 字节、`bytes=-` 是整文件的 206、`bytes=abc` 回 200）只有
//! 拿 Node 的原始响应才能钉住。头只比路由自己设的；`date` / `connection` / `keep-alive` /
//! `transfer-encoding` 由各自的 HTTP 栈决定，不参与比较。
//!
//! 临时树里的 `<root>` 统一替换成**正斜杠**形式：会话文件的 `cwd` 要嵌在 JSON 里，反斜杠会把
//! JSON 弄坏（录制脚本与这里必须同一口径）。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use axum::body::Body;
use axum::http::{Request, header};
use http_body_util::BodyExt;
use meow_server::config::Config;
use serde::Deserialize;
use tower::ServiceExt;

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../fixtures/assets");

/// 传输层头：Node 与 hyper 各自决定，不属于路由契约。
const TRANSPORT_HEADERS: [&str; 4] = ["connection", "date", "keep-alive", "transfer-encoding"];

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CaseTable {
    token: String,
    root_placeholder: String,
    /// 每个用例都会先铺一份的公共树。
    base: BTreeMap<String, String>,
    cases: Vec<Case>,
}

#[derive(Deserialize)]
struct Case {
    name: String,
    /// 在 `base` 之上追加（或覆盖）的文件。
    #[serde(default)]
    tree: BTreeMap<String, String>,
    request: CaseRequest,
    /// 额外请求头（现在的用例只有 `range`）。
    #[serde(default)]
    headers: BTreeMap<String, String>,
}

#[derive(Deserialize)]
struct CaseRequest {
    pathname: String,
    /// 键值对按下标顺序编码：同名键的"首个生效"语义也要能钉住。
    #[serde(default)]
    query: Vec<(String, String)>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Recording {
    status: u16,
    headers: BTreeMap<String, String>,
    body_base64: String,
}

fn fixtures_dir() -> PathBuf {
    Path::new(FIXTURES).to_path_buf()
}

fn load_table() -> CaseTable {
    let text = std::fs::read_to_string(fixtures_dir().join("cases.json")).expect(
        "meowcode-rs/fixtures/assets/cases.json is missing: run `node scripts/rust-assets-contract.mjs write`",
    );
    serde_json::from_str(&text).expect("cases.json must parse")
}

fn load_recording(name: &str) -> Recording {
    let path = fixtures_dir().join("node").join(format!("{name}.json"));
    let text = std::fs::read_to_string(&path).unwrap_or_else(|error| {
        panic!(
            "{} is missing ({error}): run `node scripts/rust-assets-contract.mjs record`",
            path.display()
        )
    });
    serde_json::from_str(&text).expect("recording must parse")
}

fn temp_root(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "meow-assets-contract-{name}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("sessions")).unwrap();
    root
}

fn materialize(root: &Path, tree: &BTreeMap<String, String>, placeholder: &str) {
    let root_posix = root.to_string_lossy().replace('\\', "/");
    for (relative, content) in tree {
        let file = relative
            .split('/')
            .fold(root.to_path_buf(), |path, part| path.join(part));
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, content.replace(placeholder, &root_posix)).unwrap();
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

/// 录制里的 body 用 base64 存：测试不引第三方 crate，手写一个够用的解码器。
fn base64_decode(text: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len() / 4 * 3);
    let mut buffer = 0u32;
    let mut bits = 0u32;
    for byte in text.bytes() {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => break,
            // 换行等空白跳过
            _ => continue,
        };
        buffer = (buffer << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
        }
    }
    out
}

fn body_preview(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let mut preview: String = text.chars().take(160).collect();
    if text.chars().count() > 160 {
        preview.push('…');
    }
    format!("{preview:?} ({} bytes)", bytes.len())
}

/// 只看路由自己设置的头；名称统一小写后逐项比较。
fn comparable_headers(entries: impl Iterator<Item = (String, String)>) -> BTreeMap<String, String> {
    entries
        .filter(|(name, _)| !TRANSPORT_HEADERS.contains(&name.as_str()))
        .collect()
}

async fn run_case(table: &CaseTable, case: &Case) -> Result<(), String> {
    let root = temp_root(&case.name);
    materialize(&root, &table.base, &table.root_placeholder);
    materialize(&root, &case.tree, &table.root_placeholder);
    let root_posix = root.to_string_lossy().replace('\\', "/");

    let app = meow_server::build(&Config {
        token: table.token.clone(),
        port: 0,
        sessions_dir: root.join("sessions"),
        version: meow_protocol::APP_VERSION.to_owned(),
        workspace: root.join("workspace"),
        home_dir: root.clone(),
    });

    let query = case
        .request
        .query
        .iter()
        .map(|(key, value)| {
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

    let mut request = Request::builder()
        .method("GET")
        .uri(uri.as_str())
        .header(header::AUTHORIZATION, format!("Bearer {}", table.token));
    for (name, value) in &case.headers {
        request = request.header(name.as_str(), value.as_str());
    }

    let response = app
        .router
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let recording = load_recording(&case.name);

    let status = response.status().as_u16();
    let actual_headers = comparable_headers(
        response
            .headers()
            .iter()
            .map(|(name, value)| {
                (
                    name.as_str().to_owned(),
                    value.to_str().unwrap_or_default().to_owned(),
                )
            })
            .collect::<Vec<_>>()
            .into_iter(),
    );
    let expected_headers = comparable_headers(recording.headers.clone().into_iter());
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let expected_body = base64_decode(&recording.body_base64);
    let _ = std::fs::remove_dir_all(&root);

    let mut mismatches = Vec::new();
    if status != recording.status {
        mismatches.push(format!(
            "status: Node {}, Rust {status}\n    body: {}",
            recording.status,
            body_preview(&bytes)
        ));
    }
    for (name, expected) in &expected_headers {
        match actual_headers.get(name) {
            Some(actual) if actual == expected => {}
            Some(actual) => mismatches.push(format!(
                "header `{name}`: Node {expected:?}, Rust {actual:?}"
            )),
            None => mismatches.push(format!(
                "header `{name}`: Node {expected:?}, Rust <missing>"
            )),
        }
    }
    for name in actual_headers.keys() {
        // axum 的 Route 会按 body 的 size hint 自动补 content-length，而 Node 的
        // sendJson / 416 走 chunked（没有这个头）：两者语义等价，只在 Node 也带这个头的
        // 用例里比（上面的循环已经比过了），多出来的不算失败。
        if !expected_headers.contains_key(name) && name != "content-length" {
            mismatches.push(format!(
                "header `{name}`: Node <missing>, Rust {:?}",
                actual_headers[name]
            ));
        }
    }
    if bytes.as_ref() != expected_body.as_slice() {
        mismatches.push(format!(
            "body:\n    Node: {}\n    Rust: {}",
            body_preview(&expected_body),
            body_preview(&bytes)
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
async fn asset_and_stream_routes_match_the_node_server_byte_for_byte() {
    let table = load_table();
    assert!(table.cases.len() >= 50, "the case table looks truncated");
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
