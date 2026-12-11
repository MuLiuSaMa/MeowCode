//! 多 server 的连接 / 摘除：并发、失败隔离、断线摘除。
//!
//! 对齐 `src/plugins/mcp.ts` 的 `start`（`Promise.all` 连接全部 server，单 server 失败不影响
//! 其他 server）与 `handleClose`（摘掉该 server 的工具，之后 `callTool` 回
//! `MCP server "<name>" is not connected.`）。这里的假 client 直接把 `list_tools` 的耗时当成
//! 握手耗时，用来证明连接是并发而不是串行。

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::future::BoxFuture;
use meow_mcp::client::{McpClient, RequestOptions};
use meow_mcp::config::McpServerConfig;
use meow_mcp::errors::McpFailure;
use meow_mcp::manager::{ClientFactory, McpManager, McpManagerOptions, ServerStatus};
use meow_mcp::oauth::DefaultOAuthProviderFactory;
use meow_mcp::registry::{MemoryToolRegistry, ToolRegistry};
use serde_json::{Value, json};

type EnvFn = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

struct FakeClient {
    tools: Vec<&'static str>,
    handshake_failure: Option<&'static str>,
    handshake_delay: Duration,
    closed: AtomicBool,
    on_close: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

impl FakeClient {
    fn ready(tools: Vec<&'static str>) -> Arc<Self> {
        Arc::new(Self {
            tools,
            handshake_failure: None,
            handshake_delay: Duration::ZERO,
            closed: AtomicBool::new(false),
            on_close: Mutex::new(None),
        })
    }

    fn failing(message: &'static str) -> Arc<Self> {
        Arc::new(Self {
            tools: Vec::new(),
            handshake_failure: Some(message),
            handshake_delay: Duration::ZERO,
            closed: AtomicBool::new(false),
            on_close: Mutex::new(None),
        })
    }

    fn slow(tools: Vec<&'static str>, delay: Duration) -> Arc<Self> {
        Arc::new(Self {
            tools,
            handshake_failure: None,
            handshake_delay: delay,
            closed: AtomicBool::new(false),
            on_close: Mutex::new(None),
        })
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    /// 模拟传输层掉线：SDK 会先调 `onclose`，再让调用方看到连接没了。
    fn drop_connection(&self) {
        self.closed.store(true, Ordering::SeqCst);
        let callback = self.on_close.lock().expect("close 回调锁未被毒化").clone();
        if let Some(callback) = callback {
            callback();
        }
    }
}

impl McpClient for FakeClient {
    fn list_tools<'a>(
        &'a self,
        _params: Option<Value>,
        _options: RequestOptions,
    ) -> BoxFuture<'a, Result<Value, McpFailure>> {
        Box::pin(async move {
            if !self.handshake_delay.is_zero() {
                tokio::time::sleep(self.handshake_delay).await;
            }
            if let Some(message) = self.handshake_failure {
                return Err(McpFailure::plain(message));
            }
            let tools: Vec<Value> = self
                .tools
                .iter()
                .map(|name| {
                    json!({
                        "name": name,
                        "description": format!("fake tool {name}"),
                        "inputSchema": { "type": "object" },
                    })
                })
                .collect();
            Ok(json!({ "tools": tools }))
        })
    }

    fn call_tool<'a>(
        &'a self,
        params: Value,
        _options: RequestOptions,
    ) -> BoxFuture<'a, Result<Value, McpFailure>> {
        Box::pin(async move {
            let tool = params
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            Ok(json!({
                "content": [{ "type": "text", "text": format!("fake:{tool}") }],
            }))
        })
    }

    fn list_resources<'a>(
        &'a self,
        _params: Option<Value>,
        _options: RequestOptions,
    ) -> BoxFuture<'a, Result<Value, McpFailure>> {
        Box::pin(async { Err(McpFailure::plain("fake client has no resources")) })
    }

    fn read_resource<'a>(
        &'a self,
        _params: Value,
        _options: RequestOptions,
    ) -> BoxFuture<'a, Result<Value, McpFailure>> {
        Box::pin(async { Err(McpFailure::plain("fake client has no resources")) })
    }

    fn server_capabilities(&self) -> Option<Value> {
        None
    }

    fn close<'a>(&'a self) -> BoxFuture<'a, ()> {
        self.closed.store(true, Ordering::SeqCst);
        Box::pin(async {})
    }

    fn set_on_close(&self, callback: Option<Arc<dyn Fn() + Send + Sync>>) {
        *self.on_close.lock().expect("close 回调锁未被毒化") = callback;
    }
}

struct FakeFactory {
    clients: Mutex<HashMap<String, Arc<FakeClient>>>,
}

impl ClientFactory for FakeFactory {
    fn create<'a>(
        &'a self,
        _config: McpServerConfig,
        server_name: Option<String>,
    ) -> BoxFuture<'a, Result<Arc<dyn McpClient>, McpFailure>> {
        let name = server_name.unwrap_or_default();
        let client = self
            .clients
            .lock()
            .expect("假 client 表未被毒化")
            .get(&name)
            .cloned();
        Box::pin(async move {
            client
                .map(|client| client as Arc<dyn McpClient>)
                .ok_or_else(|| McpFailure::plain(format!("no fake client for \"{name}\"")))
        })
    }
}

struct Harness {
    manager: McpManager,
    registry: Arc<MemoryToolRegistry>,
    clients: HashMap<String, Arc<FakeClient>>,
}

fn harness(clients: Vec<(&str, Arc<FakeClient>)>, reconnect_delays: Vec<u64>) -> Harness {
    let clients: HashMap<String, Arc<FakeClient>> = clients
        .into_iter()
        .map(|(name, client)| (name.to_owned(), client))
        .collect();
    let factory = Arc::new(FakeFactory {
        clients: Mutex::new(clients.clone()),
    });
    let env: EnvFn = Arc::new(|_| None);
    let oauth = Arc::new(DefaultOAuthProviderFactory::new(env.clone()));
    let registry = Arc::new(MemoryToolRegistry::new());
    let manager = McpManager::new(McpManagerOptions {
        registry: registry.clone(),
        factory,
        env,
        oauth,
        home_dir: Some(std::env::temp_dir().to_string_lossy().into_owned()),
        reconnect_delays,
    });
    Harness {
        manager,
        registry,
        clients,
    }
}

fn config() -> McpServerConfig {
    McpServerConfig::from_value(json!({ "command": "fake" }))
}

fn servers(names: &[&str]) -> Vec<(String, McpServerConfig)> {
    names
        .iter()
        .map(|name| ((*name).to_owned(), config()))
        .collect()
}

#[tokio::test]
async fn one_broken_server_does_not_affect_the_other() {
    let harness = harness(
        vec![
            ("good", FakeClient::ready(vec!["alpha", "beta"])),
            ("bad", FakeClient::failing("handshake exploded")),
        ],
        vec![60_000],
    );

    harness.manager.start(servers(&["bad", "good"]), None).await;

    let good = harness.manager.status_of("good").expect("good 有状态");
    assert_eq!(good.status, ServerStatus::Ready);
    assert_eq!(good.tool_count, 2);

    let bad = harness.manager.status_of("bad").expect("bad 有状态");
    assert_eq!(bad.status, ServerStatus::Failed);
    assert_eq!(bad.tool_count, 0);
    assert_eq!(bad.error.as_deref(), Some("handshake exploded"));

    assert_eq!(
        harness.registry.names(),
        vec!["mcp__good__alpha".to_owned(), "mcp__good__beta".to_owned()],
        "失败 server 不能往工具清单里写任何东西"
    );
    assert!(harness.clients["bad"].is_closed(), "失败的连接必须被关掉");

    let called = harness
        .manager
        .call_tool("good", "alpha", json!({}), None)
        .await;
    assert!(called.ok);
    assert_eq!(called.output, "fake:alpha");

    let missing = harness
        .manager
        .call_tool("bad", "anything", json!({}), None)
        .await;
    assert!(!missing.ok);
    assert_eq!(missing.output, "MCP server \"bad\" is not connected.");
}

#[tokio::test]
async fn connects_servers_concurrently() {
    let harness = harness(
        vec![
            ("one", FakeClient::slow(vec!["a"], Duration::from_secs(1))),
            ("two", FakeClient::slow(vec!["b"], Duration::from_secs(1))),
        ],
        vec![60_000],
    );

    let started = Instant::now();
    harness.manager.start(servers(&["one", "two"]), None).await;
    let elapsed = started.elapsed();

    assert_eq!(
        harness.manager.status_of("one").map(|state| state.status),
        Some(ServerStatus::Ready)
    );
    assert_eq!(
        harness.manager.status_of("two").map(|state| state.status),
        Some(ServerStatus::Ready)
    );
    assert!(
        elapsed >= Duration::from_millis(950),
        "两个 1s 握手至少该花掉 1s，实际 {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_millis(1900),
        "串行会花 2s 以上；并发应在 1s 量级，实际 {elapsed:?}"
    );
}

#[tokio::test]
async fn disconnect_removes_tools_and_keeps_the_node_error_text() {
    let harness = harness(
        vec![("remote", FakeClient::ready(vec!["alpha"]))],
        vec![60_000],
    );

    harness.manager.start(servers(&["remote"]), None).await;
    assert_eq!(
        harness.registry.names(),
        vec!["mcp__remote__alpha".to_owned()]
    );

    harness
        .manager
        .disconnect("remote")
        .await
        .expect("已存在的 server 可以断开");

    assert!(
        harness.registry.names().is_empty(),
        "断开后工具必须从清单里移除"
    );
    let state = harness.manager.status_of("remote").expect("entry 还在");
    assert_eq!(state.status, ServerStatus::Failed);
    assert_eq!(state.tool_count, 0);
    assert!(harness.clients["remote"].is_closed());

    let missing = harness
        .manager
        .call_tool("remote", "alpha", json!({}), None)
        .await;
    assert!(!missing.ok);
    assert_eq!(missing.output, "MCP server \"remote\" is not connected.");

    assert!(
        harness.manager.disconnect("nope").await.is_err(),
        "未知 server 与 authorize / revoke 一样报错"
    );
}

#[tokio::test]
async fn transport_close_unregisters_tools() {
    let harness = harness(
        vec![("remote", FakeClient::ready(vec!["alpha"]))],
        vec![60_000],
    );

    harness.manager.start(servers(&["remote"]), None).await;
    assert_eq!(
        harness.registry.names(),
        vec!["mcp__remote__alpha".to_owned()]
    );

    harness.clients["remote"].drop_connection();

    assert!(
        harness.registry.names().is_empty(),
        "掉线后工具必须从清单里移除"
    );
    let state = harness.manager.status_of("remote").expect("entry 还在");
    assert_eq!(state.status, ServerStatus::Connecting);
    assert_eq!(state.tool_count, 0);

    let missing = harness
        .manager
        .call_tool("remote", "alpha", json!({}), None)
        .await;
    assert_eq!(missing.output, "MCP server \"remote\" is not connected.");
}
