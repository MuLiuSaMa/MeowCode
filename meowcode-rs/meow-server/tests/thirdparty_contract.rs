//! 第三方市场读路由的契约测试：Rust 的响应与**上游请求序列**必须与 Node 录制的逐字节相等。
//!
//! - 用例表：`meowcode-rs/fixtures/thirdparty/cases.json`；
//! - 录制：`node scripts/rust-thirdparty-contract.mjs record` 写到 `fixtures/thirdparty/node/`。
//!
//! 比三样东西：状态码 / 响应头 / **序列化后的响应体字符串**（键序是契约），外加 Node 实际
//! 发出的上游 URL 序列（`fetchLog`）。后者把重试次数、游标参数、409 owner 重试、图标下载与
//! 图标缓存全部钉死——只比响应体的话，「少试一次」「缓存没命中」这类漂移是看不出来的。
//!
//! 路由还没挂进 `meow_server::build()`（主会话统一挂），所以这里自己搭一个只含两条路由的
//! Router，把 `routes_thirdparty::list_with` / `detail_with` 包成处理器——每个用例一个全新的
//! `ThirdPartySource`（Node 那边也是每个用例一个全新的进程，内存缓存不能跨用例复用）。
//!
//! 传输用 `net::Transport` 的桩实现（读同一份 `cases.json` 里的 `stub.routes`），不发真实请求。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Body;
use axum::extract::RawQuery;
use axum::http::{Request, header};
use axum::routing::get;
use http_body_util::BodyExt;
use meow_marketplace::thirdparty::{BoxFuture, ThirdPartyOptions, ThirdPartySource, net};
use meow_server::routes_thirdparty;
use serde::Deserialize;
use serde_json::{Map, Value};
use tower::ServiceExt;

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../fixtures/thirdparty");

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CaseTable {
    token: String,
    #[allow(dead_code)]
    root_placeholder: String,
    cases: Vec<Case>,
}

#[derive(Deserialize)]
struct Case {
    name: String,
    requests: Vec<CaseRequest>,
    #[serde(default)]
    tree: BTreeMap<String, String>,
    #[serde(default)]
    stub: Stub,
}

#[derive(Deserialize)]
struct CaseRequest {
    path: String,
    #[serde(default)]
    query: Option<Map<String, Value>>,
}

#[derive(Deserialize, Default)]
struct Stub {
    #[serde(default)]
    routes: Vec<Route>,
}

#[derive(Deserialize, Clone)]
struct Route {
    #[serde(default)]
    host: Option<String>,
    path: String,
    #[serde(default)]
    params: Map<String, Value>,
    #[serde(default)]
    absent: Vec<String>,
    #[serde(default)]
    responses: Vec<StubResponse>,
}

#[derive(Deserialize, Clone)]
struct StubResponse {
    #[serde(default)]
    status: Option<u16>,
    #[serde(default)]
    json: Option<Value>,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    base64: Option<String>,
    #[serde(default)]
    headers: Map<String, Value>,
    #[serde(default)]
    delay_ms: Option<u64>,
    #[serde(default)]
    throw: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RecordedResponse {
    status: u16,
    content_type: Option<String>,
    cache_control: Option<String>,
    /// Node 的 `JSON.stringify(body)` 原文：比的是这个字符串本身。
    body_text: String,
    body: Value,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Recording {
    responses: Vec<RecordedResponse>,
    fetch_log: Vec<String>,
}

fn fixtures_dir() -> PathBuf {
    Path::new(FIXTURES).to_path_buf()
}

fn load_table() -> CaseTable {
    let text = std::fs::read_to_string(fixtures_dir().join("cases.json")).expect(
        "meowcode-rs/fixtures/thirdparty/cases.json is missing: run `node scripts/rust-thirdparty-contract.mjs write`",
    );
    serde_json::from_str(&text).expect("cases.json must parse")
}

fn load_recording(name: &str) -> Recording {
    let path = fixtures_dir().join("node").join(format!("{name}.json"));
    let text = std::fs::read_to_string(&path).unwrap_or_else(|error| {
        panic!(
            "{} is missing ({error}): run `node scripts/rust-thirdparty-contract.mjs record`",
            path.display()
        )
    });
    serde_json::from_str(&text).expect("recording must parse")
}

fn temp_root(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "meow-thirdparty-contract-{name}-{}",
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

fn decode_base64(text: &str) -> Vec<u8> {
    // 用例里只有 PNG 头这种 4 字节一组的短串：手写解码，不引第二个 base64 依赖
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut bits = 0u32;
    let mut count = 0u32;
    let mut out = Vec::new();
    for byte in text.bytes().filter(|byte| *byte != b'=') {
        let Some(index) = ALPHABET.iter().position(|candidate| *candidate == byte) else {
            continue;
        };
        bits = (bits << 6) | index as u32;
        count += 6;
        if count >= 8 {
            count -= 8;
            out.push((bits >> count) as u8);
        }
    }
    out
}

/// 桩传输：与 `fixtures/thirdparty/stub-fetch.mjs` 逐条同语义。
struct StubTransport {
    routes: Vec<Route>,
    counters: Mutex<Vec<usize>>,
    log: Mutex<Vec<String>>,
}

impl StubTransport {
    fn new(stub: &Stub) -> Self {
        Self {
            routes: stub.routes.clone(),
            counters: Mutex::new(vec![0; stub.routes.len()]),
            log: Mutex::new(Vec::new()),
        }
    }

    fn log(&self) -> Vec<String> {
        self.log.lock().unwrap().clone()
    }
}

/// `(host, pathname, 已解码的 query 参数)`。
type UrlParts = (String, String, Vec<(String, String)>);

fn url_parts(url: &str) -> Option<UrlParts> {
    let (_, rest) = url.split_once("://")?;
    let (authority, after) = match rest.find(['/', '?', '#']) {
        Some(index) => (&rest[..index], &rest[index..]),
        None => (rest, ""),
    };
    let host = authority.split('@').next_back().unwrap_or(authority);
    let host = host.split(':').next().unwrap_or(host).to_owned();
    let (pathname, query) = match after.split_once('?') {
        Some((pathname, query)) => (pathname, query),
        None => (after, ""),
    };
    let params = query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| match pair.split_once('=') {
            Some((key, value)) => (key.to_owned(), value.to_owned()),
            None => (pair.to_owned(), String::new()),
        })
        .collect();
    Some((host, pathname.to_owned(), params))
}

impl net::Transport for StubTransport {
    fn send<'a>(
        &'a self,
        request: net::HttpRequest,
    ) -> BoxFuture<'a, Result<net::HttpResponse, net::TransportError>> {
        Box::pin(async move {
            self.log.lock().unwrap().push(request.url.clone());
            let Some((host, pathname, params)) = url_parts(&request.url) else {
                return Err(net::TransportError::Connect(format!(
                    "Failed to parse URL from {}",
                    request.url
                )));
            };
            // 桩里的 params 值是原始字符串（Node 的 `searchParams.get` 已经解码过一次）
            let params: Vec<(String, String)> = params
                .into_iter()
                .map(|(key, value)| (percent_decode(&key), percent_decode(&value)))
                .collect();
            for (index, route) in self.routes.iter().enumerate() {
                if let Some(expected) = &route.host {
                    if *expected != host {
                        continue;
                    }
                }
                if route.path != pathname {
                    continue;
                }
                if !route.params.iter().all(|(key, value)| {
                    params
                        .iter()
                        .any(|(name, actual)| name == key && actual == value.as_str().unwrap_or(""))
                }) {
                    continue;
                }
                if route
                    .absent
                    .iter()
                    .any(|key| params.iter().any(|(name, _)| name == key))
                {
                    continue;
                }
                let call = {
                    let mut counters = self.counters.lock().unwrap();
                    let call = counters[index];
                    counters[index] += 1;
                    call
                };
                let responses = if route.responses.is_empty() {
                    return Err(net::TransportError::Connect("empty stub route".to_owned()));
                } else {
                    &route.responses
                };
                let entry = &responses[call.min(responses.len() - 1)];
                if let Some(delay) = entry.delay_ms {
                    tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
                }
                if let Some(message) = &entry.throw {
                    return Err(net::TransportError::Connect(message.clone()));
                }
                let body = match (&entry.base64, &entry.json, &entry.text) {
                    (Some(base64), _, _) => decode_base64(base64),
                    (None, Some(json), _) => serde_json::to_vec(json).unwrap_or_default(),
                    (None, None, Some(text)) => text.clone().into_bytes(),
                    (None, None, None) => Vec::new(),
                };
                let headers = entry
                    .headers
                    .iter()
                    .map(|(key, value)| {
                        (key.clone(), value.as_str().unwrap_or_default().to_owned())
                    })
                    .collect();
                return Ok(net::HttpResponse {
                    status: entry.status.unwrap_or(200),
                    headers,
                    body: Box::pin(meow_marketplace::thirdparty::futures_util::stream::iter(
                        vec![Ok::<Vec<u8>, net::TransportError>(body)],
                    )),
                });
            }
            Ok(net::HttpResponse {
                status: 404,
                headers: Vec::new(),
                body: Box::pin(meow_marketplace::thirdparty::futures_util::stream::iter(
                    vec![Ok::<Vec<u8>, net::TransportError>(b"not found".to_vec())],
                )),
            })
        })
    }
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            if let Ok(byte) = u8::from_str_radix(&input[index + 1..index + 3], 16) {
                out.push(byte);
                index += 3;
                continue;
            }
        }
        if bytes[index] == b'+' {
            out.push(b' ');
        } else {
            out.push(bytes[index]);
        }
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn router(source: Arc<ThirdPartySource>, home: PathBuf) -> Router {
    let list_source = source.clone();
    let list_home = home.clone();
    let detail_source = source;
    let detail_home = home;
    Router::new()
        .route(
            "/marketplace/thirdparty",
            get(move |query: RawQuery| {
                let source = list_source.clone();
                let home = list_home.clone();
                async move { routes_thirdparty::list_with(&source, &home, query.0.as_deref()).await }
            }),
        )
        .route(
            "/marketplace/thirdparty/detail",
            get(move |query: RawQuery| {
                let source = detail_source.clone();
                let home = detail_home.clone();
                async move { routes_thirdparty::detail_with(&source, &home, query.0.as_deref()).await }
            }),
        )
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

    let transport = Arc::new(StubTransport::new(&case.stub));
    // 退避换成不真的睡：尝试次数不变，只是不用等 1.5s / 3s / 4.5s
    let sleep: meow_marketplace::thirdparty::Sleep = Arc::new(|_delay| Box::pin(async {}));
    let options = ThirdPartyOptions {
        sleep: Some(sleep),
        ..ThirdPartyOptions::default()
    };
    let source = Arc::new(ThirdPartySource::new(transport.clone(), options));
    let router = router(source, root.clone());
    let recording = load_recording(&case.name);

    let mut mismatches = Vec::new();
    if recording.responses.len() != case.requests.len() {
        mismatches.push(format!(
            "request count: {} recorded responses vs {} requests",
            recording.responses.len(),
            case.requests.len()
        ));
    }

    for (index, request) in case.requests.iter().enumerate() {
        let Some(expected) = recording.responses.get(index) else {
            continue;
        };
        let mut uri = request.path.clone();
        if let Some(query) = &request.query {
            let encoded = query
                .iter()
                .map(|(key, value)| {
                    format!(
                        "{}={}",
                        form_urlencode_component(key),
                        form_urlencode_component(value.as_str().unwrap_or_default())
                    )
                })
                .collect::<Vec<_>>()
                .join("&");
            if !encoded.is_empty() {
                uri.push('?');
                uri.push_str(&encoded);
            }
        }
        let http_request = Request::builder()
            .method("GET")
            .uri(&uri)
            .header(header::AUTHORIZATION, format!("Bearer {}", table.token))
            .body(Body::empty())
            .unwrap();
        let response = router.clone().oneshot(http_request).await.unwrap();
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

        let label = format!("request #{index} ({uri})");
        if status != expected.status {
            mismatches.push(format!(
                "{label}: status Node {} vs Rust {status}\n  body: {body_text}",
                expected.status
            ));
        }
        if let Some(value) = &expected.content_type {
            if content_type != *value {
                mismatches.push(format!(
                    "{label}: content-type Node {value:?} vs Rust {content_type:?}"
                ));
            }
        }
        if let Some(value) = &expected.cache_control {
            if cache_control != *value {
                mismatches.push(format!(
                    "{label}: cache-control Node {value:?} vs Rust {cache_control:?}"
                ));
            }
        }
        if body_text != expected.body_text {
            let parsed: Value = serde_json::from_str(&body_text).unwrap_or(Value::Null);
            let structural = first_difference(&expected.body, &parsed, "")
                .map(|(pointer, node, rust)| {
                    format!("body at `{pointer}`:\n    Node: {node}\n    Rust: {rust}\n  ")
                })
                .unwrap_or_else(|| {
                    "body values are equal but the serialized text differs\n  ".to_owned()
                });
            mismatches.push(format!(
                "{label}: {structural}bodyText:\n    Node: {}\n    Rust: {body_text}",
                expected.body_text
            ));
        }
    }

    let log = transport.log();
    // Node 的两个源是 `Promise.all` 并发跑的，跨源的交错次序取决于时序（不可复刻，也不该钉死）。
    // 所以：整体按**多重集**比（次数与 URL 集合），再按**每个 host 各自的先后**比
    // （409 → `?owner=` 重试这类同源次序必须保住）。
    let mut node_sorted = recording.fetch_log.clone();
    node_sorted.sort();
    let mut rust_sorted = log.clone();
    rust_sorted.sort();
    if node_sorted != rust_sorted {
        mismatches.push(format!(
            "upstream requests differ:\n    Node: {:?}\n    Rust: {log:?}",
            recording.fetch_log
        ));
    } else {
        let mut hosts: Vec<String> = log
            .iter()
            .filter_map(|url| url_parts(url).map(|(host, _, _)| host))
            .collect();
        hosts.sort();
        hosts.dedup();
        for host in hosts {
            let node: Vec<&String> = recording
                .fetch_log
                .iter()
                .filter(|url| url_parts(url).is_some_and(|(name, _, _)| name == host))
                .collect();
            let rust: Vec<&String> = log
                .iter()
                .filter(|url| url_parts(url).is_some_and(|(name, _, _)| name == host))
                .collect();
            if node != rust {
                mismatches.push(format!(
                    "upstream request order for {host} differs:\n    Node: {node:?}\n    Rust: {rust:?}"
                ));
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

#[tokio::test(flavor = "multi_thread")]
async fn thirdparty_routes_match_the_node_server_byte_for_byte() {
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
