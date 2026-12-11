//! 官方市场 + 社区来源读路由的契约测试：Rust 的响应必须与 Node 录制的**逐字节**相等，
//! 每一步发出的 HTTP 请求集合也必须一致。
//!
//! - 用例表：`meowcode-rs/fixtures/marketplace/cases.json`（78 条）；
//! - 录制：`node scripts/rust-marketplace-contract.mjs record` 写到
//!   `meowcode-rs/fixtures/marketplace/node/`。
//!
//! 比的是 `bodyText`——**序列化后的字符串**，不是 JSON 值相等。键序是契约：
//! `{ items: [{ …index.json 原样键序…, installed, envReady?, oauthCapable? }], icons }`。
//! `serde_json` 开了 `preserve_order`，所以这里能直接比字符串。
//!
//! 社区源会发真实 HTTP：录制时 Node 的 `globalThis.fetch` 被桩掉（`fetch-stub.mjs`），
//! 这里对应地把 `meow_providers::net::Transport` 换成桩实现，**一个字节都不发到网络上**。
//! 每一步的请求 URL 集合也进契约——缓存命中（零请求）、`refresh=1`（重拉树）、限流重试
//! （树被请求两次）全靠它钉住。集合按 URL 排序后比：Node 的 `mapLimited` 并发 12，
//! 发起顺序不确定，集合是确定的。
//!
//! 路由本身还没挂进 `meow_server::build()`（主会话统一挂），所以这里自己搭一个只含这四条
//! 路由的 Router，用与 `build()` 相同的方式构造 `AppState`。
//!
//! 改了 Node 端的市场 / 社区路由时：先重新录制，再跑这里。还绿说明两边仍然一致；红了就是漂移。

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Body;
use axum::http::{Request, header};
use axum::routing::get;
use http_body_util::BodyExt;
use meow_marketplace::community::{CommunityOptions, CommunitySource, current_iso, net};
use meow_server::{AppInner, AppState};
use meow_store::SessionCatalog;
use serde::Deserialize;
use serde_json::Value;
use tower::ServiceExt;

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../fixtures/marketplace");

// ---------------------------------------------------------------------------
// fixtures
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CaseTable {
    token: String,
    root_placeholder: String,
    now_placeholder: String,
    cases: Vec<Case>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Case {
    name: String,
    /// `MEOWCODE_MARKETPLACE_DIR`：缺省 = 完全不注入这个变量；`""` = 注入空串。
    #[serde(default)]
    bundles: Option<String>,
    /// 用例专属的进程环境变量（`envReady` 读的就是它们）。
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    dirs: Vec<String>,
    #[serde(default)]
    tree: BTreeMap<String, String>,
    /// 十六进制内容（图标之类的二进制）。
    #[serde(default)]
    binaries: BTreeMap<String, String>,
    #[serde(default)]
    stub: Option<Stub>,
    steps: Vec<Step>,
}

#[derive(Deserialize)]
struct Stub {
    #[serde(default)]
    #[allow(dead_code)]
    hosts: Vec<String>,
    rules: Vec<StubRule>,
}

#[derive(Deserialize)]
struct StubRule {
    #[serde(rename = "match")]
    matcher: String,
    responses: Vec<StubResponse>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StubResponse {
    #[serde(default)]
    status: u16,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    body_hex: Option<String>,
}

#[derive(Deserialize)]
struct Step {
    path: String,
    #[serde(default)]
    query: Option<BTreeMap<String, String>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Recording {
    responses: Vec<RecordedResponse>,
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
    requests: Vec<String>,
}

fn fixtures_dir() -> PathBuf {
    Path::new(FIXTURES).to_path_buf()
}

fn load_table() -> CaseTable {
    let text = std::fs::read_to_string(fixtures_dir().join("cases.json")).expect(
        "meowcode-rs/fixtures/marketplace/cases.json is missing: run `node scripts/rust-marketplace-contract.mjs write`",
    );
    serde_json::from_str(&text).expect("cases.json must parse")
}

fn load_recording(name: &str) -> Recording {
    let path = fixtures_dir().join("node").join(format!("{name}.json"));
    let text = std::fs::read_to_string(&path).unwrap_or_else(|error| {
        panic!(
            "{} is missing ({error}): run `node scripts/rust-marketplace-contract.mjs record`",
            path.display()
        )
    });
    serde_json::from_str(&text).expect("recording must parse")
}

// ---------------------------------------------------------------------------
// 桩传输（对应 Node 侧的 `fetch-stub.mjs`）
// ---------------------------------------------------------------------------

struct StubTransport {
    rules: Vec<StubRule>,
    counters: Mutex<Vec<usize>>,
    log: Mutex<Vec<String>>,
}

impl StubTransport {
    fn new(rules: Vec<StubRule>) -> Self {
        let count = rules.len();
        Self {
            rules,
            counters: Mutex::new(vec![0; count]),
            log: Mutex::new(Vec::new()),
        }
    }

    fn requests_since(&self, from: usize) -> Vec<String> {
        let log = self
            .log
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut out: Vec<String> = log[from..].to_vec();
        out.sort();
        out
    }

    fn request_count(&self) -> usize {
        self.log
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }
}

impl net::Transport for StubTransport {
    fn send<'a>(
        &'a self,
        request: net::HttpRequest,
    ) -> Pin<
        Box<
            dyn std::future::Future<Output = Result<net::HttpResponse, net::TransportError>>
                + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            self.log
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(request.url.clone());
            let Some(index) = self
                .rules
                .iter()
                .position(|rule| request.url.contains(&rule.matcher))
            else {
                return Ok(text_response(599, b"no stub rule".to_vec()));
            };
            let used = {
                let mut counters = self
                    .counters
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let used = counters[index];
                counters[index] = used + 1;
                used
            };
            let rule = &self.rules[index];
            let response = &rule.responses[used.min(rule.responses.len() - 1)];
            let body = match &response.body_hex {
                Some(hex) => decode_hex(hex),
                None => response.body.clone().unwrap_or_default().into_bytes(),
            };
            Ok(stream_response(response.status, body))
        })
    }
}

fn text_response(status: u16, body: Vec<u8>) -> net::HttpResponse {
    stream_response(status, body)
}

fn stream_response(status: u16, body: Vec<u8>) -> net::HttpResponse {
    net::HttpResponse {
        status,
        headers: Vec::new(),
        body: Box::pin(tokio_stream::iter(vec![
            Ok::<Vec<u8>, net::TransportError>(body),
        ])),
    }
}

// ---------------------------------------------------------------------------
// 工具
// ---------------------------------------------------------------------------

fn decode_hex(text: &str) -> Vec<u8> {
    assert!(text.len() % 2 == 0, "hex fixture must have an even length");
    (0..text.len() / 2)
        .map(|index| {
            u8::from_str_radix(&text[index * 2..index * 2 + 2], 16).expect("hex digits only")
        })
        .collect()
}

fn temp_root(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "meow-marketplace-contract-{name}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("sessions")).unwrap();
    root
}

fn materialize(root: &Path, case: &Case, table: &CaseTable) {
    for relative in &case.dirs {
        std::fs::create_dir_all(root.join(relative)).unwrap();
    }
    for (relative, content) in &case.tree {
        let file = root.join(relative);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, substitute(content, root, table)).unwrap();
    }
    for (relative, hex) in &case.binaries {
        let file = root.join(relative);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, decode_hex(hex)).unwrap();
    }
}

/// `<root>` / `<now>` 占位符替换——**必须在序列化之前**做，否则 Windows 的反斜杠会破坏 JSON。
fn substitute(text: &str, root: &Path, table: &CaseTable) -> String {
    text.replace(&table.root_placeholder, &root.to_string_lossy())
        .replace(&table.now_placeholder, &current_iso())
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

// ---------------------------------------------------------------------------
// 单条用例
// ---------------------------------------------------------------------------

async fn run_case(
    table: &CaseTable,
    case: &Case,
    env_keys: &BTreeSet<String>,
) -> Result<(), String> {
    let root = temp_root(&case.name);
    materialize(&root, case, table);

    // 环境：每个用例把「会用到的全部键」要么设上、要么删掉——Node 侧 buildEnv 会把外层
    // 的 MEOWCODE_* 整个过滤掉，所以这里必须显式清干净，否则上一个用例的值会漏进来。
    for key in env_keys {
        match case.env.get(key) {
            Some(value) => unsafe { std::env::set_var(key, value) },
            None => unsafe { std::env::remove_var(key) },
        }
    }
    match &case.bundles {
        None => unsafe { std::env::remove_var("MEOWCODE_MARKETPLACE_DIR") },
        Some(dir) if dir.is_empty() => unsafe { std::env::set_var("MEOWCODE_MARKETPLACE_DIR", "") },
        Some(dir) => unsafe { std::env::set_var("MEOWCODE_MARKETPLACE_DIR", root.join(dir)) },
    }

    let transport = Arc::new(StubTransport::new(case.stub.as_ref().map_or_else(
        Vec::new,
        |stub| {
            // 规则里的占位符（当前没有用到）也走一遍替换，保持两边同形
            stub.rules
                .iter()
                .map(|rule| StubRule {
                    matcher: rule.matcher.clone(),
                    responses: rule
                        .responses
                        .iter()
                        .map(|response| StubResponse {
                            status: response.status,
                            body: response
                                .body
                                .as_ref()
                                .map(|text| substitute(text, &root, table)),
                            body_hex: response.body_hex.clone(),
                        })
                        .collect(),
                })
                .collect()
        },
    )));
    let source = CommunitySource::with_client(
        net::Client::new(Arc::clone(&transport) as Arc<dyn net::Transport>),
        CommunityOptions::default(),
    );
    // 每个用例一份全新的内存 / 图标缓存（Node 侧是每个用例一个全新进程）
    meow_server::routes_marketplace::install_community_source(Some(source));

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
        .route(
            "/marketplace",
            get(meow_server::routes_marketplace::marketplace_list),
        )
        .route(
            "/marketplace/detail",
            get(meow_server::routes_marketplace::marketplace_detail),
        )
        .route(
            "/marketplace/community",
            get(meow_server::routes_marketplace::marketplace_community),
        )
        .route(
            "/marketplace/community/detail",
            get(meow_server::routes_marketplace::marketplace_community_detail),
        )
        .with_state(state);

    let recording = load_recording(&case.name);
    let mut mismatches = Vec::new();
    if recording.responses.len() != case.steps.len() {
        mismatches.push(format!(
            "steps: Node recorded {} responses for {} steps",
            recording.responses.len(),
            case.steps.len()
        ));
    }

    for (index, step) in case.steps.iter().enumerate() {
        let Some(expected) = recording.responses.get(index) else {
            break;
        };
        let mut uri = step.path.clone();
        if let Some(query) = &step.query {
            let encoded = query
                .iter()
                .map(|(key, value)| {
                    format!(
                        "{}={}",
                        form_urlencode_component(key),
                        form_urlencode_component(&substitute(value, &root, table))
                    )
                })
                .collect::<Vec<_>>()
                .join("&");
            if !encoded.is_empty() {
                uri.push('?');
                uri.push_str(&encoded);
            }
        }

        let before = transport.request_count();
        let request = Request::builder()
            .method("GET")
            .uri(&uri)
            .header(header::AUTHORIZATION, format!("Bearer {}", table.token))
            .body(Body::empty())
            .unwrap();
        let response = router.clone().oneshot(request).await.unwrap();
        let requests = transport.requests_since(before);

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

        let step_label = format!("step {index} ({})", step.path);
        if status != expected.status {
            mismatches.push(format!(
                "{step_label} status: Node {}, Rust {status}\n  body: {body_text}",
                expected.status
            ));
        }
        if let Some(wanted) = &expected.content_type
            && content_type != *wanted
        {
            mismatches.push(format!(
                "{step_label} content-type: Node {wanted:?}, Rust {content_type:?}"
            ));
        }
        if let Some(wanted) = &expected.cache_control
            && cache_control != *wanted
        {
            mismatches.push(format!(
                "{step_label} cache-control: Node {wanted:?}, Rust {cache_control:?}"
            ));
        }
        if body_text != expected.body_text {
            // 键序不一致时 JSON 值仍然相等，所以先给出第一处结构差异，再把两边的原文摆出来
            let parsed: Value = serde_json::from_str(&body_text).unwrap_or(Value::Null);
            let structural = first_difference(&expected.body, &parsed, "")
                .map(|(pointer, wanted, actual)| {
                    format!("body at `{pointer}`:\n    Node: {wanted}\n    Rust: {actual}\n  ")
                })
                .unwrap_or_else(|| {
                    "body values are equal but the serialized text differs\n  ".to_owned()
                });
            mismatches.push(format!(
                "{step_label} {structural}bodyText:\n    Node: {}\n    Rust: {body_text}",
                expected.body_text
            ));
        }
        if requests != expected.requests {
            mismatches.push(format!(
                "{step_label} requests:\n    Node: {:?}\n    Rust: {requests:?}",
                expected.requests
            ));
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

#[tokio::test]
async fn marketplace_routes_match_the_node_server_byte_for_byte() {
    let table = load_table();
    assert!(table.cases.len() >= 60, "the case table looks truncated");

    // 全表用到的环境变量键：每个用例都要把它们逐个「设上或删掉」，不能只管自己那几个
    let env_keys: BTreeSet<String> = table
        .cases
        .iter()
        .flat_map(|case| case.env.keys().cloned())
        .collect();
    let saved: Vec<(String, Option<std::ffi::OsString>)> = env_keys
        .iter()
        .map(|key| (key.clone(), std::env::var_os(key)))
        .collect();

    let mut failures = Vec::new();
    for case in &table.cases {
        if let Err(failure) = run_case(&table, case, &env_keys).await {
            failures.push(failure);
        }
    }

    meow_server::routes_marketplace::install_community_source(None);
    for (key, value) in saved {
        match value {
            Some(value) => unsafe { std::env::set_var(&key, value) },
            None => unsafe { std::env::remove_var(&key) },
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
