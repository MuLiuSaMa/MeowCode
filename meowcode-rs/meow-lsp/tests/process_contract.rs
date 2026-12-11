//! 进程档契约：本地假 LSP 服务器上的 initialize、请求/响应、诊断推送、超时、断连与进程清理。
//!
//! fixtures 由 `node scripts/rust-lsp-contract.mjs record` 录制：Node 与 Rust 各自拉起
//! `meowcode-rs/fixtures/lsp/fake-lsp-server.mjs` / `fake-tsserver.mjs`，收发报文写进
//! `<cwd>/transcript.jsonl`，这里逐条比对（临时目录与进程号已归一成占位符）。

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use meow_lsp::abort::AbortSignal;
use meow_lsp::client::{LspError, RequestOptions, RpcConnection, RpcOptions, RpcProtocol};
use meow_lsp::js::to_node_json_string;
use meow_lsp::manager::{DiagnoseInput, LspManager};
use meow_lsp::path;
use serde_json::{Map, Value};

static COUNTER: AtomicUsize = AtomicUsize::new(0);

fn fixtures_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crate 目录有父目录")
        .join("fixtures")
        .join("lsp")
}

fn read_fixture(name: &str) -> Value {
    let file = fixtures_dir().join(name);
    let text = std::fs::read_to_string(&file)
        .unwrap_or_else(|error| panic!("读取 {} 失败：{error}", file.display()));
    serde_json::from_str(&text).expect("fixture 是合法 JSON")
}

fn node_command() -> String {
    std::env::var("MEOWCODE_NODE").unwrap_or_else(|_| "node".to_owned())
}

struct TempDir(PathBuf);

impl TempDir {
    /// 目录名与录制端一致（`meowcode-lsp-contract-<name>`）：`workspaceFolders[0].name` 就是
    /// `basename(root)`，随机后缀会让两端的 transcript 对不上。
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("meowcode-lsp-contract-{name}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        let _ = COUNTER.fetch_add(1, Ordering::SeqCst);
        Self(dir)
    }

    fn path(&self) -> &str {
        self.0.to_str().expect("临时目录是 UTF-8")
    }

    fn write(&self, relative: &str, content: &str) {
        let target = self.0.join(relative);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).expect("建父目录");
        }
        std::fs::write(target, content).expect("写文件");
    }

    fn join(&self, relative: &str) -> String {
        path::join(&[self.path(), relative])
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        // 子进程已经被 taskkill 掉；Windows 上句柄释放有延迟，删不掉也不该让测试红。
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// 与录制端 / 假服务器同口径的归一化。
fn normalize_root(text: &str, root: &str) -> String {
    let root_uri = path::to_file_url(root);
    let root_forward = root.replace('\\', "/");
    let variants = [
        (root_uri, "<ROOT_URI>"),
        (root_forward, "<ROOT_FWD>"),
        (root.to_owned(), "<ROOT>"),
    ];
    let mut out = text.to_owned();
    for (needle, replacement) in variants {
        out = out.replace(&needle, replacement);
        let escaped = to_node_json_string(&Value::String(needle.clone()));
        let escaped = escaped
            .strip_prefix('"')
            .and_then(|value| value.strip_suffix('"'))
            .unwrap_or(&escaped)
            .to_owned();
        out = out.replace(&escaped, replacement);
    }
    replace_process_id(&out)
}

fn replace_process_id(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let needle: Vec<char> = "\"processId\":".chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut index = 0usize;
    while index < chars.len() {
        if index + needle.len() <= chars.len() && chars[index..index + needle.len()] == needle[..] {
            let mut end = index + needle.len();
            if end < chars.len() && chars[end] == '-' {
                end += 1;
            }
            let digits_start = end;
            while end < chars.len() && chars[end].is_ascii_digit() {
                end += 1;
            }
            if end > digits_start {
                out.push_str("\"processId\":\"<PID>\"");
                index = end;
                continue;
            }
        }
        out.push(chars[index]);
        index += 1;
    }
    out
}

/// 读 transcript：返回（去掉 pid 的条目, 服务端 pid）。
fn read_transcript(root: &str) -> (Vec<Value>, Option<u32>) {
    let file = path::join(&[root, "transcript.jsonl"]);
    let Ok(text) = std::fs::read_to_string(&file) else {
        return (Vec::new(), None);
    };
    let mut entries = Vec::new();
    let mut pid = None;
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let Ok(mut entry) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if entry.get("event").and_then(Value::as_str) == Some("started") {
            pid = entry
                .get("pid")
                .and_then(Value::as_u64)
                .map(|value| value as u32);
            // pid 每次运行都不同：比对时去掉，存活性检查单独用。
            if let Some(object) = entry.as_object_mut() {
                object.remove("pid");
            }
        }
        entries.push(entry);
    }
    (entries, pid)
}

fn is_pid_alive(pid: u32) -> bool {
    #[cfg(windows)]
    {
        let output = std::process::Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH"])
            .output();
        match output {
            Ok(output) => String::from_utf8_lossy(&output.stdout).contains(&pid.to_string()),
            Err(_) => false,
        }
    }
    #[cfg(unix)]
    {
        std::process::Command::new("kill")
            .args(["-0", &pid.to_string()])
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
    }
}

/// 轮询直到进程消失；返回 `true` 表示超时后仍然活着（= 没清理干净）。
async fn wait_for_exit(pid: Option<u32>) -> bool {
    let Some(pid) = pid else {
        return false;
    };
    for _ in 0..100 {
        if !is_pid_alive(pid) {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    true
}

fn error_json(error: &LspError) -> Value {
    let name = match error {
        LspError::Unavailable(_) => "LspUnavailableError",
        LspError::Rpc(_) => "RpcError",
        LspError::Other(_) => "Error",
    };
    let mut map = Map::new();
    map.insert("name".to_owned(), Value::String(name.to_owned()));
    map.insert(
        "message".to_owned(),
        Value::String(error.message().to_owned()),
    );
    Value::Object(map)
}

fn error_result(result: Result<Value, LspError>) -> Value {
    match result {
        Ok(value) => value,
        Err(error) => error_json(&error),
    }
}

fn scenario<'a>(fixture: &'a Value, name: &str) -> &'a Value {
    fixture["scenarios"]
        .as_array()
        .expect("scenarios")
        .iter()
        .find(|item| item["name"].as_str() == Some(name))
        .unwrap_or_else(|| panic!("fixture 里没有场景 {name}"))
}

fn assert_transcript(root: &str, expected: &Value, name: &str) -> Option<u32> {
    let (entries, pid) = read_transcript(root);
    let expected: Vec<Value> = expected.as_array().expect("transcript").to_vec();
    assert_eq!(
        entries.len(),
        expected.len(),
        "场景 {name} 的 transcript 条数\n实际：{}\n期望：{}",
        to_node_json_string(&Value::Array(entries.clone())),
        to_node_json_string(&Value::Array(expected.clone()))
    );
    for (index, (actual, expected)) in entries.iter().zip(expected.iter()).enumerate() {
        assert_eq!(actual, expected, "场景 {name} 的 transcript 第 {index} 条");
    }
    pid
}

fn fake_lsp_path() -> String {
    fixtures_dir()
        .join("fake-lsp-server.mjs")
        .to_string_lossy()
        .into_owned()
}

fn fake_tsserver_path() -> String {
    fixtures_dir()
        .join("fake-tsserver.mjs")
        .to_string_lossy()
        .into_owned()
}

fn lsp_config(command: &str, script: &str) -> String {
    format!(
        r#"{{"servers":{{"fake":{{"command":{},"args":[{}],"extensions":["fake"],"languageId":"plaintext"}}}}}}"#,
        to_node_json_string(&Value::String(command.to_owned())),
        to_node_json_string(&Value::String(script.to_owned()))
    )
}

// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn generic_lsp_server_pushes_diagnostics_and_refreshes_on_did_change() {
    let fixture = read_fixture("process.json");
    let expected = scenario(&fixture, "lsp-basic");

    let workspace = TempDir::new("lsp-basic");
    workspace.write(
        ".meowcode/lsp.json",
        &lsp_config(&node_command(), &fake_lsp_path()),
    );
    workspace.write("a.fake", "BAD\n");

    let file = workspace.join("a.fake");
    let manager = LspManager::new();
    let first = manager
        .diagnose(DiagnoseInput {
            cwd: workspace.path().to_owned(),
            files: vec![file.clone()],
            signal: None,
            timeout_ms: Some(15_000.0),
        })
        .await;
    std::fs::write(&file, "OK\n").expect("改写文件");
    let second = manager
        .diagnose(DiagnoseInput {
            cwd: workspace.path().to_owned(),
            files: vec![file.clone()],
            signal: None,
            timeout_ms: Some(15_000.0),
        })
        .await;
    manager.dispose_all();

    let mut result = Map::new();
    result.insert("first".to_owned(), first.to_value());
    result.insert("second".to_owned(), second.to_value());
    let actual = normalize_root(
        &to_node_json_string(&Value::Object(result)),
        workspace.path(),
    );
    assert_eq!(
        actual,
        expected["result"].as_str().expect("result"),
        "lsp-basic 的结果"
    );

    let pid = assert_transcript(workspace.path(), &expected["transcript"], "lsp-basic");
    assert_eq!(
        wait_for_exit(pid).await,
        expected["aliveAfterDispose"].as_bool().expect("alive"),
        "dispose 之后语言服务器进程必须被清掉"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn manager_times_out_when_the_server_never_publishes() {
    let fixture = read_fixture("process.json");
    let expected = scenario(&fixture, "lsp-no-publish-times-out");

    let workspace = TempDir::new("lsp-no-publish-times-out");
    workspace.write(
        ".meowcode/lsp.json",
        &lsp_config(&node_command(), &fake_lsp_path()),
    );
    workspace.write("fixture-behavior.json", r#"{"mode":"no-publish"}"#);
    workspace.write("a.fake", "BAD\n");

    let manager = LspManager::new();
    let result = manager
        .diagnose(DiagnoseInput {
            cwd: workspace.path().to_owned(),
            files: vec![workspace.join("a.fake")],
            signal: None,
            timeout_ms: Some(1_000.0),
        })
        .await;
    manager.dispose_all();

    let actual = normalize_root(&to_node_json_string(&result.to_value()), workspace.path());
    assert_eq!(
        actual,
        expected["result"].as_str().expect("result"),
        "超时场景的结果"
    );

    let pid = assert_transcript(
        workspace.path(),
        &expected["transcript"],
        "lsp-no-publish-times-out",
    );
    assert_eq!(
        wait_for_exit(pid).await,
        expected["aliveAfterDispose"].as_bool().expect("alive")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn missing_command_degrades_to_unavailable() {
    let fixture = read_fixture("process.json");
    let expected = scenario(&fixture, "lsp-command-missing");

    let workspace = TempDir::new("lsp-command-missing");
    workspace.write(
        ".meowcode/lsp.json",
        r#"{"servers":{"missing":{"command":"meowcode-no-such-lsp-binary","args":[],"extensions":["nope"]}}}"#,
    );
    workspace.write("a.nope", "x\n");

    let manager = LspManager::new();
    let result = manager
        .diagnose(DiagnoseInput {
            cwd: workspace.path().to_owned(),
            files: vec![workspace.join("a.nope")],
            signal: None,
            timeout_ms: Some(5_000.0),
        })
        .await;
    manager.dispose_all();

    let actual = normalize_root(&to_node_json_string(&result.to_value()), workspace.path());
    assert_eq!(
        actual,
        expected["result"].as_str().expect("result"),
        "命令不存在时的降级结果"
    );
    assert_transcript(
        workspace.path(),
        &expected["transcript"],
        "lsp-command-missing",
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn tsserver_adapter_maps_diagnostics() {
    let fixture = read_fixture("process.json");
    let expected = scenario(&fixture, "tsserver-basic");

    let workspace = TempDir::new("tsserver-basic");
    workspace.write(
        ".meowcode/lsp.json",
        &format!(
            r#"{{"typescript":{{"serverPath":{}}}}}"#,
            to_node_json_string(&Value::String(fake_tsserver_path()))
        ),
    );
    workspace.write("a.ts", "BAD\n");

    let file = workspace.join("a.ts");
    let manager = LspManager::new();
    let first = manager
        .diagnose(DiagnoseInput {
            cwd: workspace.path().to_owned(),
            files: vec![file.clone()],
            signal: None,
            timeout_ms: Some(15_000.0),
        })
        .await;
    std::fs::write(&file, "const ok = 1;\n").expect("改写文件");
    let second = manager
        .diagnose(DiagnoseInput {
            cwd: workspace.path().to_owned(),
            files: vec![file.clone()],
            signal: None,
            timeout_ms: Some(15_000.0),
        })
        .await;
    manager.dispose_all();

    let mut result = Map::new();
    result.insert("first".to_owned(), first.to_value());
    result.insert("second".to_owned(), second.to_value());
    let actual = normalize_root(
        &to_node_json_string(&Value::Object(result)),
        workspace.path(),
    );
    assert_eq!(
        actual,
        expected["result"].as_str().expect("result"),
        "tsserver 场景的结果"
    );

    let pid = assert_transcript(workspace.path(), &expected["transcript"], "tsserver-basic");
    assert_eq!(
        wait_for_exit(pid).await,
        expected["aliveAfterDispose"].as_bool().expect("alive")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn rpc_connection_handles_requests_notifications_and_server_requests() {
    let fixture = read_fixture("process.json");
    let expected = scenario(&fixture, "rpc-basic");

    let workspace = TempDir::new("rpc-basic");
    workspace.write(
        "fixture-behavior.json",
        r#"{"serverRequests":["workspace/configuration","window/showMessageRequest"]}"#,
    );

    let notifications: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let requests: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let exits: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));

    let notification_sink = Arc::clone(&notifications);
    let request_sink = Arc::clone(&requests);
    let exit_sink = Arc::clone(&exits);

    let connection = RpcConnection::spawn(RpcOptions {
        command: node_command(),
        args: vec![fake_lsp_path()],
        cwd: workspace.path().to_owned(),
        protocol: RpcProtocol::JsonRpc,
        env: None,
        on_request: Some(Arc::new(move |method, params| {
            let mut entry = Map::new();
            entry.insert("method".to_owned(), Value::String(method.to_owned()));
            entry.insert("params".to_owned(), params.clone());
            request_sink.lock().unwrap().push(Value::Object(entry));
            if method == "workspace/configuration" {
                let count = params
                    .get("items")
                    .and_then(Value::as_array)
                    .map(Vec::len)
                    .unwrap_or(0);
                return Ok(Value::Array(vec![Value::Null; count]));
            }
            Ok(Value::Null)
        })),
        on_notification: Some(Arc::new(move |method, params| {
            let mut entry = Map::new();
            entry.insert("method".to_owned(), Value::String(method.to_owned()));
            entry.insert("params".to_owned(), params.clone());
            notification_sink.lock().unwrap().push(Value::Object(entry));
        })),
        on_exit: Some(Arc::new(move |code, signal| {
            let mut entry = Map::new();
            entry.insert(
                "code".to_owned(),
                code.map_or(Value::Null, |code| Value::Number(code.into())),
            );
            entry.insert(
                "signal".to_owned(),
                signal.map_or(Value::Null, Value::String),
            );
            exit_sink.lock().unwrap().push(Value::Object(entry));
        })),
    })
    .expect("拉起假服务器");

    let mut init_params = Map::new();
    init_params.insert(
        "processId".to_owned(),
        meow_lsp::js::js_number_value(f64::from(std::process::id())),
    );
    let mut client_info = Map::new();
    client_info.insert("name".to_owned(), Value::String("contract".to_owned()));
    init_params.insert("clientInfo".to_owned(), Value::Object(client_info));
    init_params.insert(
        "rootUri".to_owned(),
        Value::String(path::to_file_url(workspace.path())),
    );

    let initialize = connection
        .request(
            "initialize",
            Some(Value::Object(init_params)),
            RequestOptions {
                timeout_ms: Some(5_000),
                signal: None,
            },
        )
        .await
        .expect("initialize 应当成功");

    connection.notify("initialized", Some(Value::Object(Map::new())));

    let mut document = Map::new();
    document.insert(
        "uri".to_owned(),
        Value::String(path::to_file_url(&workspace.join("a.fake"))),
    );
    document.insert(
        "languageId".to_owned(),
        Value::String("plaintext".to_owned()),
    );
    document.insert("version".to_owned(), Value::Number(1.into()));
    document.insert("text".to_owned(), Value::String("BAD\n".to_owned()));
    let mut did_open = Map::new();
    did_open.insert("textDocument".to_owned(), Value::Object(document));
    connection.notify("textDocument/didOpen", Some(Value::Object(did_open)));

    let mut echo_params = Map::new();
    echo_params.insert("a".to_owned(), Value::Number(1.into()));
    let echo = connection
        .request(
            "echo",
            Some(Value::Object(echo_params)),
            RequestOptions {
                timeout_ms: Some(5_000),
                signal: None,
            },
        )
        .await
        .expect("echo 应当成功");

    tokio::time::sleep(Duration::from_millis(200)).await;
    let stderr = connection.stderr();
    // dispose 之后的 exit 回调是异步的：先快照，结果才可复现。
    let exits_snapshot = exits.lock().unwrap().clone();
    connection.dispose();

    let mut result = Map::new();
    result.insert("initialize".to_owned(), initialize);
    result.insert("echo".to_owned(), echo);
    result.insert(
        "notifications".to_owned(),
        Value::Array(notifications.lock().unwrap().clone()),
    );
    result.insert(
        "requests".to_owned(),
        Value::Array(requests.lock().unwrap().clone()),
    );
    result.insert("exits".to_owned(), Value::Array(exits_snapshot));
    result.insert("stderr".to_owned(), Value::String(stderr));

    let actual = normalize_root(
        &to_node_json_string(&Value::Object(result)),
        workspace.path(),
    );
    assert_eq!(
        actual,
        expected["result"].as_str().expect("result"),
        "rpc-basic 的结果"
    );

    let pid = assert_transcript(workspace.path(), &expected["transcript"], "rpc-basic");
    assert_eq!(
        wait_for_exit(pid).await,
        expected["aliveAfterDispose"].as_bool().expect("alive")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn rpc_connection_times_out_and_honours_abort_signals() {
    let fixture = read_fixture("process.json");
    let expected = scenario(&fixture, "rpc-timeout-and-abort");

    let workspace = TempDir::new("rpc-timeout-and-abort");
    workspace.write("fixture-behavior.json", r#"{"hangMethods":["hang"]}"#);

    let connection = RpcConnection::spawn(RpcOptions {
        command: node_command(),
        args: vec![fake_lsp_path()],
        cwd: workspace.path().to_owned(),
        protocol: RpcProtocol::JsonRpc,
        env: None,
        on_request: None,
        on_notification: None,
        on_exit: None,
    })
    .expect("拉起假服务器");

    connection
        .request(
            "initialize",
            Some(Value::Object(Map::new())),
            RequestOptions {
                timeout_ms: Some(5_000),
                signal: None,
            },
        )
        .await
        .expect("initialize 应当成功");

    let timed_out = error_result(
        connection
            .request(
                "hang",
                Some(Value::Object(Map::new())),
                RequestOptions {
                    timeout_ms: Some(300),
                    signal: None,
                },
            )
            .await,
    );

    // 已经取消的 signal：直接拒绝，且不写报文。
    let aborted_signal = AbortSignal::new();
    aborted_signal.abort();
    let aborted = error_result(
        connection
            .request(
                "hang",
                Some(Value::Object(Map::new())),
                RequestOptions {
                    timeout_ms: Some(5_000),
                    signal: Some(aborted_signal),
                },
            )
            .await,
    );

    let pending_signal = AbortSignal::new();
    let pending = connection.request(
        "hang",
        Some(Value::Object(Map::new())),
        RequestOptions {
            timeout_ms: Some(5_000),
            signal: Some(pending_signal.clone()),
        },
    );
    let abort_handle = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        pending_signal.abort();
    });
    let aborted_while_pending = error_result(pending.await);
    abort_handle.await.expect("abort 任务");

    connection.dispose();

    let mut result = Map::new();
    result.insert("timedOut".to_owned(), timed_out);
    result.insert("aborted".to_owned(), aborted);
    result.insert("abortedWhilePending".to_owned(), aborted_while_pending);
    let actual = normalize_root(
        &to_node_json_string(&Value::Object(result)),
        workspace.path(),
    );
    assert_eq!(
        actual,
        expected["result"].as_str().expect("result"),
        "超时/取消场景的结果"
    );

    let pid = assert_transcript(
        workspace.path(),
        &expected["transcript"],
        "rpc-timeout-and-abort",
    );
    assert_eq!(
        wait_for_exit(pid).await,
        expected["aliveAfterDispose"].as_bool().expect("alive")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn rpc_connection_reports_server_disconnect() {
    let fixture = read_fixture("process.json");
    let expected = scenario(&fixture, "rpc-disconnect");

    let workspace = TempDir::new("rpc-disconnect");
    workspace.write(
        "fixture-behavior.json",
        r#"{"mode":"exit-after","exitAfter":2}"#,
    );

    let exits: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let exit_sink = Arc::clone(&exits);

    let connection = RpcConnection::spawn(RpcOptions {
        command: node_command(),
        args: vec![fake_lsp_path()],
        cwd: workspace.path().to_owned(),
        protocol: RpcProtocol::JsonRpc,
        env: None,
        on_request: None,
        on_notification: None,
        on_exit: Some(Arc::new(move |code, signal| {
            let mut entry = Map::new();
            entry.insert(
                "code".to_owned(),
                code.map_or(Value::Null, |code| Value::Number(code.into())),
            );
            entry.insert(
                "signal".to_owned(),
                signal.map_or(Value::Null, Value::String),
            );
            exit_sink.lock().unwrap().push(Value::Object(entry));
        })),
    })
    .expect("拉起假服务器");

    connection
        .request(
            "initialize",
            Some(Value::Object(Map::new())),
            RequestOptions {
                timeout_ms: Some(5_000),
                signal: None,
            },
        )
        .await
        .expect("initialize 应当成功");

    // 第二条消息发出去之后假服务器立刻退出：这条请求以 exited 拒绝。
    let pending = error_result(
        connection
            .request(
                "hang",
                Some(Value::Object(Map::new())),
                RequestOptions {
                    timeout_ms: Some(5_000),
                    signal: None,
                },
            )
            .await,
    );

    tokio::time::sleep(Duration::from_millis(300)).await;

    let after_exit = error_result(
        connection
            .request(
                "echo",
                Some(Value::Object(Map::new())),
                RequestOptions {
                    timeout_ms: Some(5_000),
                    signal: None,
                },
            )
            .await,
    );

    connection.notify("textDocument/didOpen", Some(Value::Object(Map::new())));
    connection.dispose();

    let mut result = Map::new();
    result.insert("pending".to_owned(), pending);
    result.insert("afterExit".to_owned(), after_exit);
    result.insert("notifyAfterExit".to_owned(), Value::Null);
    result.insert(
        "exits".to_owned(),
        Value::Array(exits.lock().unwrap().clone()),
    );

    let actual = normalize_root(
        &to_node_json_string(&Value::Object(result)),
        workspace.path(),
    );
    assert_eq!(
        actual,
        expected["result"].as_str().expect("result"),
        "断连场景的结果"
    );

    assert_transcript(workspace.path(), &expected["transcript"], "rpc-disconnect");
}
