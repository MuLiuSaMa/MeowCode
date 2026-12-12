//! 传输档契约：Node 与 Rust 连同一台本地假 MCP 服务器（`fixtures/mcp/fake-mcp-server.mjs`），
//! 比对 `statuses()` / 工具定义 / `callTool` / `listResources` / `readResource` / 超时 / 断连，
//! 以及假服务器记下的线路日志（握手参数、请求 id、头）。
//!
//! 录制：`node scripts/rust-mcp-contract.mjs record`
//! → `meowcode-rs/fixtures/mcp/node/<name>.json`（`JSON.stringify` 原样）。
//!
//! 全程零真实网络：假服务器只监听 127.0.0.1；SSE 传输 Node 侧没有对照物，单独自测。

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use meow_mcp::client::{JsonRpcClient, McpClient, RequestOptions};
use meow_mcp::config::McpServerConfig;
use meow_mcp::factory::{DefaultClientFactory, create_stdio_or_http_client};
use meow_mcp::manager::{McpManager, McpManagerOptions, ServerStatus};
use meow_mcp::oauth::DefaultOAuthProviderFactory;
use meow_mcp::registry::MemoryToolRegistry;
use meow_mcp::registry::ToolRegistry;
use meow_mcp::schema::to_tool_definition;
use meow_mcp::transport::Transport;
use meow_mcp::url::parse_url;
use meow_providers::net::{ReqwestTransport, Transport as HttpSender};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, BufReader};

const FAKE_SERVER: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../fixtures/mcp/fake-mcp-server.mjs"
);

fn node_bin() -> String {
    std::env::var("NODE").unwrap_or_else(|_| "node".to_owned())
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("meow-mcp-rust-{tag}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("建临时目录");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn text(&self) -> String {
        self.0.to_str().expect("路径可转字符串").to_owned()
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

type EnvFn = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

fn process_env() -> EnvFn {
    Arc::new(|name: &str| std::env::var(name).ok())
}

struct Harness {
    manager: McpManager,
    registry: Arc<MemoryToolRegistry>,
    env: EnvFn,
    http: Arc<dyn HttpSender>,
    oauth: Arc<DefaultOAuthProviderFactory>,
    _home: TempDir,
}

fn harness(reconnect_delays: Vec<u64>) -> Harness {
    let home = TempDir::new("home");
    let env = process_env();
    let registry = Arc::new(MemoryToolRegistry::new());
    let http: Arc<dyn HttpSender> = Arc::new(ReqwestTransport::new(None).expect("建 reqwest 传输"));
    let oauth = Arc::new(DefaultOAuthProviderFactory::new(env.clone()));
    let factory = Arc::new(DefaultClientFactory {
        env: env.clone(),
        http: http.clone(),
        oauth: oauth.clone(),
        home_dir: home.text(),
    });
    let manager = McpManager::new(McpManagerOptions {
        registry: registry.clone(),
        factory,
        env: env.clone(),
        oauth: oauth.clone(),
        home_dir: Some(home.text()),
        reconnect_delays,
    });
    Harness {
        manager,
        registry,
        env,
        http,
        oauth,
        _home: home,
    }
}

/// 落盘路径归一（时间戳 + 随机后缀两边不同）。
fn normalize(value: &Value) -> Value {
    match value {
        Value::String(text) => {
            let mut out = String::with_capacity(text.len());
            let mut rest = text.as_str();
            while let Some(index) = rest
                .find(".meowcode/tool-output/")
                .or_else(|| rest.find(".meowcode\\tool-output\\"))
            {
                out.push_str(&rest[..index]);
                out.push_str(".meowcode/tool-output/<saved>");
                let tail = &rest[index..];
                let end = tail
                    .find(|ch: char| ch.is_whitespace() || ch == ')')
                    .unwrap_or(tail.len());
                rest = &tail[end..];
            }
            out.push_str(rest);
            Value::String(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(normalize).collect()),
        Value::Object(map) => {
            let mut out = Map::new();
            for (key, item) in map {
                out.insert(key.clone(), normalize(item));
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

fn read_wire_log(path: &Path) -> Vec<Value> {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    raw.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str::<Value>(line).expect("线路日志是 JSON"))
        .collect()
}

fn result(
    statuses: Vec<Value>,
    tools: Option<Value>,
    calls: Option<Value>,
    resources: Option<Value>,
    wire: Vec<Value>,
) -> Value {
    let mut out = Map::new();
    out.insert("statuses".to_owned(), Value::Array(statuses));
    out.insert("tools".to_owned(), tools.unwrap_or(Value::Null));
    out.insert(
        "calls".to_owned(),
        calls.map(|value| normalize(&value)).unwrap_or(Value::Null),
    );
    out.insert(
        "resources".to_owned(),
        resources
            .map(|value| normalize(&value))
            .unwrap_or(Value::Null),
    );
    out.insert("wire".to_owned(), Value::Array(wire));
    Value::Object(out)
}

fn fixture(name: &str) -> String {
    match name {
        "stdio.manager" => include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../fixtures/mcp/node/stdio.manager.json"
        )),
        "stdio.client" => include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../fixtures/mcp/node/stdio.client.json"
        )),
        "stdio.unsupported-protocol" => include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../fixtures/mcp/node/stdio.unsupported-protocol.json"
        )),
        "stdio.disconnect" => include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../fixtures/mcp/node/stdio.disconnect.json"
        )),
        "stdio.missing-command" => include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../fixtures/mcp/node/stdio.missing-command.json"
        )),
        "stdio.unconfigured" => include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../fixtures/mcp/node/stdio.unconfigured.json"
        )),
        "stdio.restart" => include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../fixtures/mcp/node/stdio.restart.json"
        )),
        "http.json" => include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../fixtures/mcp/node/http.json.json"
        )),
        "http.sse" => include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../fixtures/mcp/node/http.sse.json"
        )),
        "http.unauthorized" => include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../fixtures/mcp/node/http.unauthorized.json"
        )),
        other => panic!("unknown transport fixture: {other}"),
    }
    .to_owned()
}

fn assert_matches(name: &str, actual: &Value) {
    let expected = fixture(name);
    let actual = serde_json::to_string(actual).expect("可序列化");
    if actual != expected {
        let expected_bytes = expected.as_bytes();
        let actual_bytes = actual.as_bytes();
        let common = expected_bytes
            .iter()
            .zip(actual_bytes)
            .take_while(|(left, right)| left == right)
            .count();
        let window = |text: &str, offset: usize| {
            let bytes = text.as_bytes();
            let mut start = offset.saturating_sub(120);
            while start > 0 && (bytes[start] & 0xc0) == 0x80 {
                start -= 1;
            }
            let mut end = (offset + 120).min(bytes.len());
            while end < bytes.len() && (bytes[end] & 0xc0) == 0x80 {
                end += 1;
            }
            text[start..end].to_owned()
        };
        panic!(
            "node/{name}.json drifted from the Node recording; re-record with \
             `node scripts/rust-mcp-contract.mjs record`\nfirst difference at byte {common}\n  \
             expected: …{}…\n  actual:   …{}…",
            window(&expected, common),
            window(&actual, common)
        );
    }
}

fn stdio_config(wire_log: &Path, extra: &[(&str, &str)]) -> Value {
    let mut env = Map::new();
    env.insert(
        "FAKE_MCP_LOG".to_owned(),
        Value::String(wire_log.to_str().expect("路径可转字符串").to_owned()),
    );
    env.insert(
        "FAKE_MCP_WATCHDOG_MS".to_owned(),
        Value::String("20000".to_owned()),
    );
    for (key, value) in extra {
        env.insert((*key).to_owned(), Value::String((*value).to_owned()));
    }
    json!({
        "command": node_bin(),
        "args": [FAKE_SERVER, "stdio"],
        "env": Value::Object(env),
    })
}

/// 与 `scripts/rust-mcp-contract.mjs` 的 `managerScenario` 同形。
async fn manager_scenario(config: Value, wire_log: &Path, workspace: &Path) -> Value {
    let harness = harness(vec![1_000, 4_000, 16_000]);
    let manager = &harness.manager;
    manager
        .start(
            vec![("fake".to_owned(), McpServerConfig::from_value(config))],
            None,
        )
        .await;
    let mut statuses = vec![manager.statuses()];

    let mut calls = Map::new();
    calls.insert(
        "echo".to_owned(),
        manager
            .call_tool("fake", "echo", json!({ "msg": "hi" }), None)
            .await
            .to_value(),
    );
    calls.insert(
        "boom".to_owned(),
        manager
            .call_tool("fake", "boom", json!({}), None)
            .await
            .to_value(),
    );
    calls.insert(
        "content".to_owned(),
        manager
            .call_tool("fake", "content", json!({}), None)
            .await
            .to_value(),
    );
    calls.insert(
        "error_result".to_owned(),
        manager
            .call_tool("fake", "error_result", json!({}), None)
            .await
            .to_value(),
    );
    calls.insert(
        "unknown_tool".to_owned(),
        manager
            .call_tool("fake", "nope", json!({}), None)
            .await
            .to_value(),
    );
    calls.insert(
        "ghost_server".to_owned(),
        manager
            .call_tool("ghost", "echo", json!({}), None)
            .await
            .to_value(),
    );

    let workspace_text = workspace.to_str().expect("路径可转字符串");
    let mut resources = Map::new();
    resources.insert(
        "list".to_owned(),
        manager.list_resources("fake", None).await.to_value(),
    );
    resources.insert(
        "list_page2".to_owned(),
        manager
            .list_resources("fake", Some("page2".to_owned()))
            .await
            .to_value(),
    );
    resources.insert(
        "list_unknown_cursor".to_owned(),
        manager
            .list_resources("fake", Some("zzz".to_owned()))
            .await
            .to_value(),
    );
    for (key, uri) in [
        ("readme", "file:///readme.md"),
        ("plain", "file:///plain.txt"),
        ("bin", "file:///bin.dat"),
        ("big", "file:///big.txt"),
        ("empty", "file:///empty"),
        ("unknown", "file:///nope"),
    ] {
        resources.insert(
            key.to_owned(),
            manager
                .read_resource("fake", uri, workspace_text)
                .await
                .to_value(),
        );
    }
    resources.insert(
        "blank_uri".to_owned(),
        manager
            .read_resource("fake", "   ", workspace_text)
            .await
            .to_value(),
    );

    statuses.push(manager.statuses());
    manager.dispose().await;
    statuses.push(manager.statuses());

    result(
        statuses,
        None,
        Some(Value::Object(calls)),
        Some(Value::Object(resources)),
        read_wire_log(wire_log),
    )
}

/// 起一台 http / sse 形态的假服务器，返回端口。
async fn start_fake_http(mode: &str, envs: &[(&str, &str)]) -> (tokio::process::Child, u16) {
    let mut command = tokio::process::Command::new(node_bin());
    command
        .args([FAKE_SERVER, mode, "--port=0"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::inherit());
    for (key, value) in envs {
        command.env(key, value);
    }
    let mut child = command.spawn().expect("起假服务器");
    let stdout = child.stdout.take().expect("有 stdout");
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    let read = tokio::time::timeout(Duration::from_secs(20), reader.read_line(&mut line)).await;
    read.expect("假服务器及时报告端口").expect("读端口行");
    let parsed: Value = serde_json::from_str(line.trim()).expect("端口行是 JSON");
    let port = parsed["port"].as_u64().expect("端口是数字") as u16;
    (child, port)
}

async fn wait_for_status(manager: &McpManager, name: &str, status: ServerStatus) -> Value {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while tokio::time::Instant::now() < deadline {
        if manager
            .status_of(name)
            .is_some_and(|state| state.status == status)
        {
            return manager.statuses();
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!(
        "server \"{name}\" never reached {status:?}: {}",
        manager.statuses()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn stdio_manager_matches_node() {
    let root = TempDir::new("stdio-manager");
    let wire_log = root.path().join("wire.jsonl");
    let workspace = TempDir::new("workspace");
    let actual = manager_scenario(stdio_config(&wire_log, &[]), &wire_log, workspace.path()).await;
    assert_matches("stdio.manager", &actual);
}

#[tokio::test(flavor = "multi_thread")]
async fn stdio_client_matches_node() {
    let root = TempDir::new("stdio-client");
    let wire_log = root.path().join("wire.jsonl");
    let harness = harness(vec![1_000, 4_000, 16_000]);
    let config = McpServerConfig::from_value(stdio_config(&wire_log, &[]));
    let client = create_stdio_or_http_client(
        &config,
        Some("fake"),
        &harness.env,
        harness.http.clone(),
        harness.oauth.as_ref(),
        &harness._home.text(),
    )
    .await
    .expect("连上假服务器");

    let listed = client
        .list_tools(None, RequestOptions::with_timeout(10_000))
        .await
        .expect("tools/list");
    let tools = listed["tools"].as_array().expect("tools 是数组");
    let definitions: Vec<Value> = tools
        .iter()
        .map(|tool| {
            let name = tool["name"].as_str().expect("工具名").to_owned();
            let description = tool
                .get("description")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| format!("(MCP tool fake/{name})"));
            let read_only = matches!(
                tool.get("annotations")
                    .and_then(|value| value.get("readOnlyHint")),
                Some(Value::Bool(true))
            );
            let mut entry = Map::new();
            entry.insert("name".to_owned(), Value::String(name.clone()));
            entry.insert("readOnly".to_owned(), Value::Bool(read_only));
            entry.insert(
                "definition".to_owned(),
                to_tool_definition(
                    &format!("mcp__fake__{name}"),
                    &description,
                    tool.get("inputSchema"),
                ),
            );
            Value::Object(entry)
        })
        .collect();

    let echo = client
        .call_tool(
            json!({ "name": "echo", "arguments": { "msg": "direct" } }),
            RequestOptions::with_timeout(5_000),
        )
        .await
        .expect("echo");
    let slow = match client
        .call_tool(
            json!({ "name": "slow", "arguments": {} }),
            RequestOptions::with_timeout(300),
        )
        .await
    {
        Ok(_) => json!({ "error": Value::Null }),
        Err(error) => json!({ "error": error.message() }),
    };
    client.close().await;

    let mut calls = Map::new();
    calls.insert("echo".to_owned(), echo);
    calls.insert("slow".to_owned(), slow);

    let actual = result(
        Vec::new(),
        Some(Value::Array(definitions)),
        Some(Value::Object(calls)),
        None,
        read_wire_log(&wire_log),
    );
    assert_matches("stdio.client", &actual);
}

#[tokio::test(flavor = "multi_thread")]
async fn stdio_unsupported_protocol_matches_node() {
    let root = TempDir::new("stdio-proto");
    let wire_log = root.path().join("wire.jsonl");
    let harness = harness(vec![1_000, 4_000, 16_000]);
    harness
        .manager
        .start(
            vec![(
                "fake".to_owned(),
                McpServerConfig::from_value(stdio_config(
                    &wire_log,
                    &[("FAKE_MCP_PROTO", "1999-01-01")],
                )),
            )],
            None,
        )
        .await;
    let statuses = vec![harness.manager.statuses()];
    harness.manager.dispose().await;
    assert_matches(
        "stdio.unsupported-protocol",
        &result(statuses, None, None, None, read_wire_log(&wire_log)),
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn stdio_disconnect_matches_node() {
    let root = TempDir::new("stdio-disconnect");
    let wire_log = root.path().join("wire.jsonl");
    let harness = harness(vec![10, 10, 10]);
    harness
        .manager
        .start(
            vec![(
                "fake".to_owned(),
                McpServerConfig::from_value(stdio_config(
                    &wire_log,
                    &[("FAKE_MCP_EXIT_AFTER", "3")],
                )),
            )],
            None,
        )
        .await;
    let mut statuses = vec![harness.manager.statuses()];
    statuses.push(wait_for_status(&harness.manager, "fake", ServerStatus::Failed).await);
    harness.manager.dispose().await;
    assert_matches(
        "stdio.disconnect",
        &result(statuses, None, None, None, read_wire_log(&wire_log)),
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn stdio_missing_command_matches_node() {
    let harness = harness(vec![1_000, 4_000, 16_000]);
    harness
        .manager
        .start(
            vec![(
                "fake".to_owned(),
                McpServerConfig::from_value(json!({ "enabled": true })),
            )],
            None,
        )
        .await;
    let statuses = vec![harness.manager.statuses()];
    harness.manager.dispose().await;
    assert_matches(
        "stdio.missing-command",
        &result(statuses, None, None, None, Vec::new()),
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn stdio_unconfigured_matches_node() {
    let harness = harness(vec![1_000, 4_000, 16_000]);
    harness
        .manager
        .start(
            vec![(
                "fake".to_owned(),
                McpServerConfig::from_value(json!({
                    "url": "http://127.0.0.1:1/mcp",
                    "headers": { "Authorization": "Bearer ${MEOW_MCP_CONTRACT_TOKEN}" }
                })),
            )],
            None,
        )
        .await;
    let statuses = vec![harness.manager.statuses()];
    harness.manager.dispose().await;
    assert_matches(
        "stdio.unconfigured",
        &result(statuses, None, None, None, Vec::new()),
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn stdio_restart_matches_node() {
    let root = TempDir::new("stdio-restart");
    let wire_log = root.path().join("wire.jsonl");
    let harness = harness(vec![1_000, 4_000, 16_000]);
    let config = stdio_config(&wire_log, &[]);
    let servers = vec![(
        "fake".to_owned(),
        McpServerConfig::from_value(config.clone()),
    )];
    harness.manager.start(servers.clone(), None).await;
    let mut statuses = vec![harness.manager.statuses()];
    // 配置没变：不该重连
    harness.manager.restart(servers).await;
    statuses.push(harness.manager.statuses());
    // 配置变了：拆掉重连
    let mut changed = config;
    changed["args"] = json!([FAKE_SERVER, "stdio", "--unused"]);
    harness
        .manager
        .restart(vec![(
            "fake".to_owned(),
            McpServerConfig::from_value(changed),
        )])
        .await;
    statuses.push(harness.manager.statuses());
    harness.manager.dispose().await;
    statuses.push(harness.manager.statuses());
    // dispose 之后工具必须全部摘掉（Node 的 teardown 会 unregister）
    assert!(
        harness.registry.names().is_empty(),
        "dispose 后仍有动态工具：{:?}",
        harness.registry.names()
    );
    assert_matches(
        "stdio.restart",
        &result(statuses, None, None, None, read_wire_log(&wire_log)),
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn http_json_matches_node() {
    let root = TempDir::new("http-json");
    let wire_log = root.path().join("wire.jsonl");
    let workspace = TempDir::new("workspace");
    let (mut child, port) = start_fake_http(
        "http",
        &[
            ("FAKE_MCP_LOG", wire_log.to_str().expect("路径")),
            ("FAKE_MCP_MODE", "json"),
            ("FAKE_MCP_WATCHDOG_MS", "20000"),
        ],
    )
    .await;
    let actual = manager_scenario(
        json!({ "url": format!("http://127.0.0.1:{port}/mcp") }),
        &wire_log,
        workspace.path(),
    )
    .await;
    let _ = child.kill().await;
    assert_matches("http.json", &actual);
}

#[tokio::test(flavor = "multi_thread")]
async fn http_sse_matches_node() {
    let root = TempDir::new("http-sse");
    let wire_log = root.path().join("wire.jsonl");
    let workspace = TempDir::new("workspace");
    let (mut child, port) = start_fake_http(
        "http",
        &[
            ("FAKE_MCP_LOG", wire_log.to_str().expect("路径")),
            ("FAKE_MCP_MODE", "sse"),
            ("FAKE_MCP_WATCHDOG_MS", "20000"),
        ],
    )
    .await;
    let actual = manager_scenario(
        json!({ "url": format!("http://127.0.0.1:{port}/mcp") }),
        &wire_log,
        workspace.path(),
    )
    .await;
    let _ = child.kill().await;
    assert_matches("http.sse", &actual);
}

#[tokio::test(flavor = "multi_thread")]
async fn http_unauthorized_matches_node() {
    let root = TempDir::new("http-401");
    let wire_log = root.path().join("wire.jsonl");
    let (mut child, port) = start_fake_http(
        "http",
        &[
            ("FAKE_MCP_LOG", wire_log.to_str().expect("路径")),
            ("FAKE_MCP_UNAUTHORIZED", "1"),
            ("FAKE_MCP_WATCHDOG_MS", "20000"),
        ],
    )
    .await;
    let harness = harness(vec![1_000, 4_000, 16_000]);
    harness
        .manager
        .start(
            vec![(
                "fake".to_owned(),
                McpServerConfig::from_value(
                    json!({ "url": format!("http://127.0.0.1:{port}/mcp") }),
                ),
            )],
            None,
        )
        .await;
    let statuses = vec![harness.manager.statuses()];
    harness.manager.dispose().await;
    let _ = child.kill().await;
    assert_matches(
        "http.unauthorized",
        &result(statuses, None, None, None, read_wire_log(&wire_log)),
    );
}

/// 旧版 HTTP+SSE 传输：`createStdioOrHttpClient` 从不选它（Node 只有 stdio 与 Streamable HTTP），
/// 这里只验证「Rust 自己连假服务器能完成握手 / 列工具 / 调工具」。
#[tokio::test(flavor = "multi_thread")]
async fn sse_transport_round_trip() {
    let root = TempDir::new("sse");
    let wire_log = root.path().join("wire.jsonl");
    let (mut child, port) = start_fake_http(
        "sse",
        &[
            ("FAKE_MCP_LOG", wire_log.to_str().expect("路径")),
            ("FAKE_MCP_WATCHDOG_MS", "20000"),
        ],
    )
    .await;

    let http: Arc<dyn HttpSender> = Arc::new(ReqwestTransport::new(None).expect("建 reqwest 传输"));
    let url = parse_url(&format!("http://127.0.0.1:{port}/sse")).expect("URL 可解析");
    let client = JsonRpcClient::connect(
        |events| {
            Arc::new(meow_mcp::transport::sse::SseTransport::new(
                url.clone(),
                Vec::new(),
                http.clone(),
                events,
            ))
        },
        "meowcode",
        "1.7.0",
    )
    .await
    .expect("SSE 握手");

    let listed = client
        .list_tools(None, RequestOptions::with_timeout(10_000))
        .await
        .expect("tools/list");
    let names: Vec<&str> = listed["tools"]
        .as_array()
        .expect("tools 是数组")
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect();
    assert!(names.contains(&"echo"), "工具目录应含 echo：{names:?}");

    let echoed = client
        .call_tool(
            json!({ "name": "echo", "arguments": { "msg": "sse" } }),
            RequestOptions::with_timeout(5_000),
        )
        .await
        .expect("tools/call");
    assert_eq!(echoed["content"][0]["text"], json!("echo:sse"));

    client.close().await;
    let _ = child.kill().await;

    // 线路日志里应能看到 initialize（带 protocolVersion）与 tools/call
    let wire = read_wire_log(&wire_log);
    assert!(
        wire.iter()
            .any(|entry| entry["message"]["method"] == json!("initialize")),
        "SSE 线路上应出现 initialize"
    );
}

/// `Transport` trait 的存在性检查（避免 trait 导入被裁掉后编译不过）。
#[test]
fn transport_trait_is_object_safe() {
    fn assert_object_safe(_: &dyn Transport) {}
    let http: Arc<dyn HttpSender> = Arc::new(ReqwestTransport::new(None).expect("建 reqwest 传输"));
    let url = parse_url("http://127.0.0.1:1/mcp").expect("URL 可解析");
    let (events, _receiver) = tokio::sync::mpsc::unbounded_channel();
    let transport = meow_mcp::transport::http::StreamableHttpTransport::new(
        url.href(),
        Vec::new(),
        http,
        events,
    );
    assert_object_safe(&transport);
}
