//! 市场写路由的契约测试：八条写路由的响应、**请求之后的文件树**与**跨进程钩子帧**必须与
//! Node 录制的逐字段相等。
//!
//! - 用例表：`meowcode-rs/fixtures/marketplace-write/cases.json`；
//! - 录制：`node scripts/rust-marketplace-write-contract.mjs record` 写到
//!   `fixtures/marketplace-write/node/`。
//!
//! 比的是**序列化后的字符串**（`bodyText`）：键序是契约，`{ ...config, mcpServers }` 把
//! `mcpServers` 放在原位还是末尾、`{ id, type, overwritten }` 的字段顺序，全都在这个字符串里。
//!
//! 写路径除了响应还比文件树：安装标记、`~/.meowcode/skills`、plugin 目录、`mcp.json` 的写入口径
//! （紧凑 JSON、无结尾换行、标记里的时间戳）只体现在树上。
//!
//! 钩子帧按整行文本比（键序 `type` 在前也是协议的一部分）。**只在 Node 真的会重载时才发**：
//!   - `install` / `uninstall` / `community/install` / `manual/import` 的 `type !== "skill"` → 一帧；
//!   - `manual/mcp` / `manual/mcp-toggle` / `mcp/remove` → 一帧；
//!   - skill-only 的四条 + `thirdparty/install`（Node 从不重载）→ **零帧**；
//!   - 400 / 404 / 409 / 上游失败 → 零帧（盘上没变，Node 不用失效）。
//!
//! **时序差异（照实实现）**：Node 对 `type === "plugin"` 是 `await reloadAfterMarketChange()`
//! 之后才回响应；Rust 只能 fire-and-forget，所以这里是「写完盘 → 发帧 → 回响应」。响应可能早于
//! Node 的重载完成，前端靠轮询 `/plugins` 与 `mcp.statuses()` 自愈。
//!
//! 路由由这里自己装（`lib.rs::build` 的 `.route(...)` 由主会话统一加）：契约测试不依赖挂载顺序，
//! 同时也就守住了「处理器是 `State<AppState>` 形态」这条约定。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{Request, header};
use axum::routing::post;
use axum::{Router, middleware};
use http_body_util::BodyExt;
use meow_marketplace::community::CommunityOptions;
use meow_marketplace::community::net;
use meow_marketplace::install::{CommunityInstaller, ThirdPartyInstaller};
use meow_marketplace::thirdparty::{BoxFuture, ThirdPartyOptions, futures_util};
use meow_server::{AppInner, AppState, auth, hooks, routes, routes_marketplace_write};
use serde::Deserialize;
use serde_json::Value;
use tower::ServiceExt;

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../fixtures/marketplace-write");

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CaseTable {
    token: String,
    root_placeholder: String,
    now_placeholder: String,
    scopes: Vec<String>,
    cases: Vec<Case>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Case {
    name: String,
    /// `MEOWCODE_MARKETPLACE_DIR`（相对 root）；缺省 = 变量不注入。
    #[serde(default)]
    bundles: Option<String>,
    #[serde(default)]
    tree: BTreeMap<String, String>,
    steps: Vec<Step>,
    #[serde(default)]
    expect_hooks: Vec<String>,
    #[serde(default)]
    stub: Option<Stub>,
}

#[derive(Deserialize)]
struct Step {
    path: String,
    #[serde(default)]
    body: Value,
}

#[derive(Deserialize)]
struct Stub {
    hosts: Vec<String>,
    rules: Vec<Rule>,
}

#[derive(Deserialize)]
struct Rule {
    #[serde(rename = "match")]
    matcher: String,
    responses: Vec<StubResponse>,
}

#[derive(Deserialize)]
struct StubResponse {
    status: u16,
    #[serde(default)]
    body: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RecordedResponse {
    status: u16,
    content_type: Option<String>,
    cache_control: Option<String>,
    body_text: String,
}

#[derive(Deserialize)]
struct Recording {
    responses: Vec<RecordedResponse>,
    tree: BTreeMap<String, String>,
}

// ---------------------------------------------------------------------------
// 桩传输（零真实网络）
// ---------------------------------------------------------------------------

struct StubTransport {
    hosts: Vec<String>,
    rules: Vec<(String, Vec<StubResponse>, Mutex<usize>)>,
}

impl StubTransport {
    /// 没有 `stub` 的用例（官方 bundles / 手动导入）一个请求都不该发：
    /// hosts 为空 → 任何请求都当传输失败，等于把「意外联网」变成一次可见的失败。
    fn new(stub: Option<&Stub>) -> Self {
        let Some(stub) = stub else {
            return Self {
                hosts: Vec::new(),
                rules: Vec::new(),
            };
        };
        Self {
            hosts: stub.hosts.clone(),
            rules: stub
                .rules
                .iter()
                .map(|rule| {
                    (
                        rule.matcher.clone(),
                        rule.responses
                            .iter()
                            .map(|response| StubResponse {
                                status: response.status,
                                body: response.body.clone(),
                            })
                            .collect::<Vec<_>>(),
                        Mutex::new(0),
                    )
                })
                .collect(),
        }
    }
}

fn stub_response(status: u16, body: String) -> net::HttpResponse {
    let bytes = body.into_bytes();
    let stream = futures_util::stream::iter(vec![Ok::<Vec<u8>, net::TransportError>(bytes)]);
    net::HttpResponse {
        status,
        headers: Vec::new(),
        body: Box::pin(stream),
    }
}

impl net::Transport for StubTransport {
    fn send<'a>(
        &'a self,
        request: net::HttpRequest,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = std::result::Result<net::HttpResponse, net::TransportError>,
                > + Send
                + 'a,
        >,
    > {
        Box::pin(async move {
            let url = request.url;
            if !self.hosts.iter().any(|host| url.contains(host.as_str())) {
                return Err(net::TransportError::Connect(format!(
                    "no stub host for {url}"
                )));
            }
            let Some(index) = self
                .rules
                .iter()
                .position(|(matcher, _, _)| url.contains(matcher.as_str()))
            else {
                return Ok(stub_response(599, "no stub rule".to_owned()));
            };
            let (_, responses, used) = &self.rules[index];
            let mut used = used.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let entry = &responses[(*used).min(responses.len() - 1)];
            *used += 1;
            Ok(stub_response(
                entry.status,
                entry.body.clone().unwrap_or_default(),
            ))
        })
    }
}

/// 第三方源的重试阶梯：契约测试不真的睡（尝试次数不变）。
fn third_party_options() -> ThirdPartyOptions {
    let sleep: Arc<dyn Fn(u64) -> BoxFuture<'static, ()> + Send + Sync> =
        Arc::new(|_| Box::pin(async {}) as BoxFuture<'static, ()>);
    ThirdPartyOptions {
        retries: 3,
        clawhub_base: "https://clawhub.ai".to_owned(),
        skillhub_base: "https://api.skillhub.cn".to_owned(),
        sleep: Some(sleep),
    }
}

// ---------------------------------------------------------------------------
// 用例跑批
// ---------------------------------------------------------------------------

fn fixtures_dir() -> PathBuf {
    Path::new(FIXTURES).to_path_buf()
}

fn load_table() -> CaseTable {
    let text = std::fs::read_to_string(fixtures_dir().join("cases.json")).expect(
        "meowcode-rs/fixtures/marketplace-write/cases.json is missing: run `node scripts/rust-marketplace-write-contract.mjs write`",
    );
    serde_json::from_str(&text).expect("cases.json must parse")
}

fn load_recording(name: &str) -> Recording {
    let path = fixtures_dir().join("node").join(format!("{name}.json"));
    let text = std::fs::read_to_string(&path).unwrap_or_else(|error| {
        panic!(
            "{} is missing ({error}): run `node scripts/rust-marketplace-write-contract.mjs record`",
            path.display()
        )
    });
    serde_json::from_str(&text).expect("recording must parse")
}

fn temp_root(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "meow-marketplace-write-{name}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("sessions")).unwrap();
    root
}

fn materialize(root: &Path, tree: &BTreeMap<String, String>, placeholder: &str) {
    let root_text = root.to_string_lossy().into_owned();
    for (relative, content) in tree {
        let file = root.join(relative);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, content.replace(placeholder, &root_text)).unwrap();
    }
}

fn read_tree(root: &Path, scopes: &[String]) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for scope in scopes {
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
    for entry in entries.filter_map(std::result::Result::ok) {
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

/// `installedAt` / `addedAt` / `cachedAt` 与临时目录每次都不同：换成占位符再比。
fn normalize(text: &str, root: &str, root_placeholder: &str, now_placeholder: &str) -> String {
    let escaped = root.replace('\\', "\\\\");
    let replaced = text
        .replace(root, root_placeholder)
        .replace(&escaped, root_placeholder);
    replace_iso(&replaced, now_placeholder)
}

/// `\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\.\d{3}Z` → 占位符（不引正则库）。
fn replace_iso(text: &str, replacement: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut index = 0;
    while index < bytes.len() {
        if index + 24 <= bytes.len() && is_iso_at(bytes, index) {
            out.push_str(replacement);
            index += 24;
            continue;
        }
        let width = utf8_width(bytes[index]);
        out.push_str(&text[index..index + width]);
        index += width;
    }
    out
}

fn is_iso_at(bytes: &[u8], at: usize) -> bool {
    const DIGITS: [usize; 17] = [0, 1, 2, 3, 5, 6, 8, 9, 11, 12, 14, 15, 17, 18, 20, 21, 22];
    if !DIGITS
        .iter()
        .all(|offset| bytes[at + offset].is_ascii_digit())
    {
        return false;
    }
    bytes[at + 4] == b'-'
        && bytes[at + 7] == b'-'
        && bytes[at + 10] == b'T'
        && bytes[at + 13] == b':'
        && bytes[at + 16] == b':'
        && bytes[at + 19] == b'.'
        && bytes[at + 23] == b'Z'
}

fn utf8_width(first: u8) -> usize {
    match first {
        0x00..=0x7f => 1,
        0xc0..=0xdf => 2,
        0xe0..=0xef => 3,
        _ => 4,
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

/// 自己装路由：`lib.rs::build` 的挂载由主会话统一做，这里只验证处理器本身。
fn router(state: AppState) -> Router {
    Router::new()
        .route(
            "/marketplace/install",
            post(routes_marketplace_write::marketplace_install),
        )
        .route(
            "/marketplace/uninstall",
            post(routes_marketplace_write::marketplace_uninstall),
        )
        .route(
            "/marketplace/community/install",
            post(routes_marketplace_write::marketplace_community_install),
        )
        .route(
            "/marketplace/thirdparty/install",
            post(routes_marketplace_write::marketplace_thirdparty_install),
        )
        .route(
            "/marketplace/manual/import",
            post(routes_marketplace_write::marketplace_manual_import),
        )
        .route(
            "/marketplace/manual/mcp",
            post(routes_marketplace_write::marketplace_manual_mcp),
        )
        .route(
            "/marketplace/manual/mcp-toggle",
            post(routes_marketplace_write::marketplace_manual_mcp_toggle),
        )
        .route(
            "/marketplace/mcp/remove",
            post(routes_marketplace_write::marketplace_mcp_remove),
        )
        .fallback(routes::not_found)
        .method_not_allowed_fallback(routes::not_found)
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth::require_token,
        ))
        .with_state(state)
}

async fn run_case(
    table: &CaseTable,
    case: &Case,
    frames: &Arc<Mutex<Vec<String>>>,
) -> Result<(), String> {
    let root = temp_root(&case.name);
    materialize(&root, &case.tree, &table.root_placeholder);
    let root_text = root.to_string_lossy().into_owned();

    // bundles：缺省 = 变量不注入（Node 侧同样没有 bundles）
    let bundles = match &case.bundles {
        Some(dir) if !dir.is_empty() => Some(Some(root.join(dir))),
        Some(_) => Some(None),
        None => Some(None),
    };
    routes_marketplace_write::set_bundles_dir_override(bundles);

    let transport = Arc::new(StubTransport::new(case.stub.as_ref()));
    routes_marketplace_write::install_community_installer(Some(CommunityInstaller::new(
        net::Client::new(Arc::clone(&transport) as Arc<dyn net::Transport>),
        CommunityOptions::default(),
    )));
    routes_marketplace_write::install_thirdparty_installer(Some(ThirdPartyInstaller::new(
        Arc::clone(&transport) as Arc<dyn net::Transport>,
        third_party_options(),
    )));

    let state = AppState {
        inner: Arc::new(AppInner {
            token: table.token.clone(),
            version: meow_protocol::APP_VERSION.to_owned(),
            catalog: Arc::new(meow_store::SessionCatalog::new(root.join("sessions"))),
            events: Arc::new(meow_server::events::EventHub::new()),
            workspace: root.join("workspace"),
            home_dir: root.clone(),
            diagnostics: std::sync::Arc::new(meow_core::diagnostics::TraceRing::new()),
        }),
    };

    let recording = load_recording(&case.name);
    if recording.responses.len() != case.steps.len() {
        return Err(format!(
            "{}: {} steps but {} recorded responses",
            case.name,
            case.steps.len(),
            recording.responses.len()
        ));
    }

    // 这一条用例之前攒下的帧（别的用例的）不算数
    frames.lock().unwrap().clear();

    let mut mismatches = Vec::new();
    for (step, expected) in case.steps.iter().zip(&recording.responses) {
        let mut body = step.body.clone();
        substitute(&mut body, &table.root_placeholder, &root_text);
        let request = Request::builder()
            .method("POST")
            .uri(&step.path)
            .header(header::AUTHORIZATION, format!("Bearer {}", table.token))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(serde_json::to_vec(&body).unwrap()))
            .unwrap();
        let response = router(state.clone()).oneshot(request).await.unwrap();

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
        let text = String::from_utf8_lossy(&bytes).into_owned();
        let actual = normalize(
            &text,
            &root_text,
            &table.root_placeholder,
            &table.now_placeholder,
        );

        if status != expected.status {
            mismatches.push(format!(
                "{}: status Node {} / Rust {status} (body {actual})",
                step.path, expected.status
            ));
        }
        if let Some(wanted) = &expected.content_type
            && content_type != *wanted
        {
            mismatches.push(format!(
                "{}: content-type Node {wanted:?} / Rust {content_type:?}",
                step.path
            ));
        }
        if let Some(wanted) = &expected.cache_control
            && cache_control != *wanted
        {
            mismatches.push(format!(
                "{}: cache-control Node {wanted:?} / Rust {cache_control:?}",
                step.path
            ));
        }
        if actual != expected.body_text {
            mismatches.push(format!(
                "{}: body\n    Node: {}\n    Rust: {actual}",
                step.path, expected.body_text
            ));
        }
    }

    let tree = read_tree(&root, &table.scopes);
    let tree: BTreeMap<String, String> = tree
        .into_iter()
        .map(|(path, content)| {
            (
                path,
                normalize(
                    &content,
                    &root_text,
                    &table.root_placeholder,
                    &table.now_placeholder,
                ),
            )
        })
        .collect();
    if tree != recording.tree {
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

    let emitted = frames.lock().unwrap().clone();
    let expected_frames: Vec<String> = case
        .expect_hooks
        .iter()
        .map(|kind| format!(r#"{{"type":"hook","kind":"{kind}"}}"#))
        .collect();
    if emitted != expected_frames {
        mismatches.push(format!(
            "hook frames:\n    expected: {expected_frames:?}\n    emitted:  {emitted:?}"
        ));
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

/// 单个用例函数串行跑：钩子出口是进程级的，并行会互相读到对方的帧。
#[tokio::test]
async fn marketplace_write_routes_match_the_node_server_field_by_field() {
    let table = load_table();
    assert!(
        table.cases.len() >= 40,
        "the case table looks truncated: {}",
        table.cases.len()
    );

    let frames = Arc::new(Mutex::new(Vec::<String>::new()));
    let collector = Arc::clone(&frames);
    hooks::set_sink(move |line| collector.lock().unwrap().push(line.to_owned()));

    let mut failures = Vec::new();
    for case in &table.cases {
        if let Err(failure) = run_case(&table, case, &frames).await {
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

/// 写路由的处理器是 `State<AppState>` 形态的 `pub async fn`：主会话往 `lib.rs::build` 里加一行
/// `.route(...)` 就能挂上，不需要再包一层。
#[test]
fn the_handlers_are_plain_state_handlers() {
    let _ = routes_marketplace_write::marketplace_install;
    let _ = routes_marketplace_write::marketplace_uninstall;
    let _ = routes_marketplace_write::marketplace_community_install;
    let _ = routes_marketplace_write::marketplace_thirdparty_install;
    let _ = routes_marketplace_write::marketplace_manual_import;
    let _ = routes_marketplace_write::marketplace_manual_mcp;
    let _ = routes_marketplace_write::marketplace_manual_mcp_toggle;
    let _ = routes_marketplace_write::marketplace_mcp_remove;
}
