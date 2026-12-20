//! 会话重启恢复契约：actor 起会话（`HostSession::load`）之后、跑第一个 job 之前，必须把上次
//! 进程留下的半截回合收尾（`fixtures/session-resume/`，由
//! `scripts/rust-session-resume-contract.mjs` 录制）。
//!
//! 比什么：
//! - **恢复后的整份会话文件**：`before` 是进程被杀那一刻的原始字节，actor 打开同一个文件后
//!   必须逐字节变成 Node `recoverSession` 录下的 `after`（补审批拒绝 / tool 配对 / 半截回答 /
//!   `turn_end(interrupted)` / 压缩收尾 / `recovery` 记录的键序全在里面）；
//! - **partial 的存亡**：恢复前 `.partial/<会话 id>.json` 的原文由 fixture 提供，actor 启动后
//!   必须被删掉、`.partial/` 目录留下；
//! - **id / 时钟消耗**：脚本化 `StoreEnv` 按 fixture 的 `recoveryIds` / `recoveryDates` 回放，
//!   启动握手返回时队列必须正好耗尽（多消耗 / 少消耗都失败）；
//! - **新回合**：恢复后的同一个 actor 投一个 prompt，回合正常跑完，文件在 `after` 之后继续追加，
//!   旧回合保持 `interrupted`、新回合 `completed`。
//!
//! 覆盖的四种中断形状（前四个 fixture）：流中断的半截回答、未闭合的 tool_call、未决审批、
//! 未完成的压缩；`half-turn-restart` 把四种形状放进同一个回合，用来验证恢复后的新回合。

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, header};
use futures_util::stream;
use http_body_util::BodyExt;
use meow_core::turn::TurnPlan;
use meow_providers::net::{
    ByteStream, Client, HttpRequest, HttpResponse, Transport, TransportError,
};
use meow_server::config::Config;
use meow_server::events::EventHub;
use meow_server::session_actor::SessionActor;
use meow_server::turn_host::{HostSession, ServerTurnHost};
use meow_session::env::format_iso_millis;
use meow_session::{Clock, IdSource, SessionError, StoreEnv};
use serde_json::{Value, json};
use tower::ServiceExt;

// ---------------------------------------------------------------------------
// fixture
// ---------------------------------------------------------------------------

const CASES: [&str; 5] = [
    "stream-interrupted",
    "tool-call-open",
    "approval-pending",
    "compaction-open",
    "half-turn-restart",
];

fn fixture_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("fixtures")
        .join("session-resume")
}

fn load_case(name: &str) -> Value {
    let path = fixture_dir().join("node").join(format!("{name}.json"));
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("读不到 {}：{error}", path.display()));
    serde_json::from_str(&text).expect("session-resume fixture 不是合法 JSON")
}

fn strings(value: &Value, key: &str) -> Vec<String> {
    value[key]
        .as_array()
        .unwrap_or_else(|| panic!("{key} 不是数组"))
        .iter()
        .map(|item| item.as_str().expect("数组元素不是字符串").to_owned())
        .collect()
}

fn assert_eq_text(label: &str, expected: &str, actual: &str) {
    if expected == actual {
        return;
    }
    let index = expected
        .char_indices()
        .zip(actual.char_indices())
        .find(|((_, left), (_, right))| left != right)
        .map(|((index, _), _)| index)
        .unwrap_or_else(|| expected.len().min(actual.len()));
    let window = |text: &str| -> String {
        let mut start = index.saturating_sub(160).min(text.len());
        while start > 0 && !text.is_char_boundary(start) {
            start -= 1;
        }
        let mut end = (index + 240).min(text.len());
        while end > start && !text.is_char_boundary(end) {
            end -= 1;
        }
        text[start..end].to_owned()
    };
    panic!(
        "{label} 不一致（第 {index} 字节）：\n期望 …{}…\n实际 …{}…",
        window(expected),
        window(actual),
    );
}

// ---------------------------------------------------------------------------
// 脚本化 id / 时钟：恢复阶段按 fixture 回放，之后给新回合兜底
// ---------------------------------------------------------------------------

struct SharedIds {
    queue: Arc<Mutex<VecDeque<String>>>,
    fallback: u64,
}

impl IdSource for SharedIds {
    fn next_uuid(&mut self) -> String {
        if let Some(uuid) = self.queue.lock().expect("uuid 队列锁中毒").pop_front() {
            return uuid;
        }
        // 恢复之后的回合：只要不撞 id，字节不再和录制比对。
        // 基数绕开 fixture 用掉的 000000xx 段，避免新条目与恢复前的 id 重复。
        self.fallback += 1;
        let counter = 0xa000_0000_u64 + self.fallback;
        format!("{counter:08x}-0000-4000-8000-{counter:012x}")
    }
}

struct SharedClock {
    dates: Arc<Mutex<VecDeque<String>>>,
    fallback: i64,
}

impl Clock for SharedClock {
    fn now_iso(&mut self) -> String {
        if let Some(date) = self.dates.lock().expect("时间戳队列锁中毒").pop_front() {
            return date;
        }
        self.fallback += 1;
        // 2026-01-02 起：fixture 的脚本化时钟停在 2026-01-01，新区间不复用
        format_iso_millis(1_767_225_600_000 + 86_400_000 + self.fallback * 1000)
    }
}

// ---------------------------------------------------------------------------
// 桩传输：一个文本回合
// ---------------------------------------------------------------------------

#[derive(Default)]
struct StubTransport {
    rounds: Mutex<VecDeque<Vec<Value>>>,
    bodies: Mutex<Vec<String>>,
}

impl StubTransport {
    fn new(rounds: Vec<Vec<Value>>) -> Self {
        Self {
            rounds: Mutex::new(rounds.into()),
            bodies: Mutex::new(Vec::new()),
        }
    }

    fn bodies(&self) -> Vec<String> {
        self.bodies.lock().expect("bodies mutex").clone()
    }
}

fn sse_bytes(frames: &[Value]) -> Vec<u8> {
    let mut text = String::new();
    for frame in frames {
        text.push_str("data: ");
        text.push_str(&frame.to_string());
        text.push_str("\n\n");
    }
    text.push_str("data: [DONE]\n\n");
    text.into_bytes()
}

impl Transport for StubTransport {
    fn send<'a>(
        &'a self,
        request: HttpRequest,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<HttpResponse, TransportError>> + Send + 'a>>
    {
        self.bodies
            .lock()
            .expect("bodies mutex")
            .push(String::from_utf8_lossy(&request.body).into_owned());
        let frames = self
            .rounds
            .lock()
            .expect("rounds mutex")
            .pop_front()
            .unwrap_or_default();
        Box::pin(async move {
            let bytes = sse_bytes(&frames);
            let body: ByteStream = Box::pin(stream::once(async move { Ok(bytes) }));
            Ok(HttpResponse {
                status: 200,
                headers: Vec::new(),
                body,
            })
        })
    }
}

fn text_frames(text: &str, input_tokens: u64) -> Vec<Value> {
    vec![
        json!({"choices": [{"delta": {"role": "assistant", "content": text}}]}),
        json!({
            "choices": [{"delta": {}, "finish_reason": "stop"}],
            "usage": {
                "prompt_tokens": input_tokens,
                "completion_tokens": 2,
                "total_tokens": input_tokens + 2
            }
        }),
    ]
}

fn provider() -> Value {
    json!({
        "id": "p",
        "name": "P",
        "protocol": "openai-chat-completions",
        "baseUrl": "http://localhost/v1",
        "apiKey": "test-key",
        "model": "m",
        "contextWindow": 128000,
        "maxTokens": 4096
    })
}

// ---------------------------------------------------------------------------
// 用例装配
// ---------------------------------------------------------------------------

struct Prepared {
    root: PathBuf,
    session_file: PathBuf,
    partial_file: PathBuf,
    session_id: String,
    before: String,
    after: String,
    partial_before: Option<String>,
    ids: Arc<Mutex<VecDeque<String>>>,
    dates: Arc<Mutex<VecDeque<String>>>,
    dirs: Vec<String>,
}

fn prepare(name: &str) -> Prepared {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let fixture = load_case(name);
    let root = std::env::temp_dir().join(format!(
        "meow-session-resume-{}-{}-{}",
        name,
        NEXT.fetch_add(1, Ordering::SeqCst),
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    let sessions = root.join("sessions");
    std::fs::create_dir_all(&sessions).expect("建 sessions 目录失败");
    std::fs::create_dir_all(root.join("workspace")).expect("建 workspace 失败");
    let session_file = sessions.join("session.jsonl");
    let before = fixture["before"]
        .as_str()
        .expect("before 不是字符串")
        .to_owned();
    std::fs::write(&session_file, &before).expect("写 before 失败");

    let session_id = fixture["sessionId"]
        .as_str()
        .expect("sessionId 不是字符串")
        .to_owned();
    let partial_file = sessions.join(".partial").join(format!("{session_id}.json"));
    let partial_before = fixture["partialBefore"].as_str().map(str::to_owned);
    if let Some(partial) = &partial_before {
        std::fs::create_dir_all(sessions.join(".partial")).expect("建 .partial 失败");
        std::fs::write(&partial_file, partial).expect("写 partial 失败");
    }
    let dirs = strings(&fixture["tree"], "dirs");

    Prepared {
        root,
        session_file,
        partial_file,
        session_id,
        before,
        after: fixture["after"]
            .as_str()
            .expect("after 不是字符串")
            .to_owned(),
        partial_before,
        ids: Arc::new(Mutex::new(strings(&fixture, "recoveryIds").into())),
        dates: Arc::new(Mutex::new(strings(&fixture, "recoveryDates").into())),
        dirs,
    }
}

fn open_session(
    path: PathBuf,
    ids: Arc<Mutex<VecDeque<String>>>,
    dates: Arc<Mutex<VecDeque<String>>>,
) -> Box<dyn FnOnce() -> Result<HostSession, SessionError> + Send> {
    Box::new(move || {
        let env = StoreEnv::new(
            Box::new(SharedIds {
                queue: ids,
                fallback: 0,
            }),
            Box::new(SharedClock { dates, fallback: 0 }),
        );
        HostSession::load_with(&path, env)
    })
}

fn host_factory(
    transport: Arc<StubTransport>,
) -> Box<dyn FnOnce() -> Result<ServerTurnHost, meow_server::turn_host::HostError> + Send> {
    Box::new(move || {
        let client =
            Client::with_request_ids(transport.clone(), Arc::new(|| "req-resume-test".to_owned()));
        Ok(ServerTurnHost::with_client(
            Arc::new(EventHub::new()),
            client,
        ))
    })
}

fn read_text(path: &Path) -> String {
    std::fs::read_to_string(path).expect("读会话文件失败")
}

fn entries(text: &str) -> Vec<Value> {
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).expect("会话行不是 JSON"))
        .collect()
}

/// 启动 actor（启动握手返回时恢复已经跑完），核对恢复后的文件，再关停。
async fn assert_startup_recovery(name: &str, prepared: &Prepared) {
    let transport = Arc::new(StubTransport::new(Vec::new()));
    let actor = SessionActor::spawn_with(
        open_session(
            prepared.session_file.clone(),
            Arc::clone(&prepared.ids),
            Arc::clone(&prepared.dates),
        ),
        host_factory(transport),
    )
    .unwrap_or_else(|error| panic!("{name}: 起 actor 失败：{error}"));

    assert_eq!(
        actor.session_id(),
        prepared.session_id,
        "{name}: 会话 id 不一致"
    );
    assert!(
        prepared.ids.lock().expect("锁中毒").is_empty(),
        "{name}: 恢复后 uuid 队列还剩值（少消耗了 id）"
    );
    assert!(
        prepared.dates.lock().expect("锁中毒").is_empty(),
        "{name}: 恢复后时间戳队列还剩值（少消耗了时间戳）"
    );
    assert!(
        prepared.before != prepared.after,
        "{name}: fixture 没有变化"
    );

    let after = read_text(&prepared.session_file);
    assert_eq_text(&format!("{name}: 恢复后的文件"), &prepared.after, &after);

    assert!(
        !prepared.partial_file.exists(),
        "{name}: 恢复后 partial 还在"
    );
    if prepared.partial_before.is_some() {
        assert!(
            prepared.dirs.iter().any(|dir| dir == ".partial"),
            "{name}: fixture 录到 .partial 目录，恢复后应当留下"
        );
    }

    actor.shutdown().await.expect("关停 actor");
    let _ = std::fs::remove_dir_all(&prepared.root);
}

// ---------------------------------------------------------------------------
// 用例
// ---------------------------------------------------------------------------

#[tokio::test]
async fn actor_startup_recovers_every_interrupted_shape_byte_for_byte() {
    for name in CASES {
        let prepared = prepare(name);
        assert_startup_recovery(name, &prepared).await;
    }
}

#[tokio::test]
async fn actor_runs_a_new_turn_after_recovering_the_half_turn() {
    let name = "half-turn-restart";
    let prepared = prepare(name);
    let transport = Arc::new(StubTransport::new(vec![text_frames("resumed fine", 36)]));
    let actor = SessionActor::spawn_with(
        open_session(
            prepared.session_file.clone(),
            Arc::clone(&prepared.ids),
            Arc::clone(&prepared.dates),
        ),
        host_factory(Arc::clone(&transport)),
    )
    .expect("起 actor");

    // 启动握手返回时恢复已经落盘：先确认文件与录制逐字节一致，再投新回合
    assert_eq_text(
        &format!("{name}: 恢复后的文件"),
        &prepared.after,
        &read_text(&prepared.session_file),
    );

    let session_id = actor.session_id().to_owned();
    let outcome = actor
        .run_turn(TurnPlan {
            session_id: session_id.clone(),
            turn_id: "t2".to_owned(),
            queue_id: None,
            text: "continue after restart".to_owned(),
            provider: provider(),
            messages: vec![json!({"role": "system", "content": "You are a test."})],
            tools: Vec::new(),
            approval_mode: "auto".to_owned(),
            workspace: Some(
                prepared
                    .root
                    .join("workspace")
                    .to_string_lossy()
                    .into_owned(),
            ),
            images: Vec::new(),
            documents: Vec::new(),
        })
        .await
        .expect("新回合");
    assert_eq!((outcome.status, outcome.tool_calls), ("completed", 0));

    let text = read_text(&prepared.session_file);
    assert!(
        text.starts_with(&prepared.after),
        "{name}: 新回合破坏了恢复后的前缀"
    );
    let appended = &text[prepared.after.len()..];
    let new_entries = entries(appended);
    let types: Vec<&str> = new_entries
        .iter()
        .map(|entry| entry["type"].as_str().expect("entry type"))
        .collect();
    assert_eq!(
        types,
        [
            "checkpoint",
            "turn_start",
            "message",
            "message",
            "usage",
            "metrics",
            "turn_end",
        ],
        "{name}: 新回合的条目形状不符"
    );
    assert_eq!(new_entries[1]["turnId"], "t2");
    assert_eq!(new_entries[1]["text"], "continue after restart");
    assert_eq!(new_entries[3]["message"]["role"], "assistant");
    assert_eq!(new_entries[3]["message"]["content"], "resumed fine");
    assert_eq!(new_entries[6]["turnId"], "t2");
    assert_eq!(new_entries[6]["status"], "completed");

    // 旧回合仍然是 interrupted，不会被新回合覆盖
    let recovered = entries(&text);
    let interrupted = recovered
        .iter()
        .find(|entry| entry["type"] == "turn_end" && entry["turnId"] == "t1")
        .expect("旧回合的 turn_end");
    assert_eq!(interrupted["status"], "interrupted");

    let bodies = transport.bodies();
    assert_eq!(bodies.len(), 1);
    assert!(bodies[0].contains("continue after restart"));

    actor.shutdown().await.expect("关停 actor");
    let _ = std::fs::remove_dir_all(&prepared.root);
}

// ---------------------------------------------------------------------------
// 生产路径：`routes_prompt` 的 actor 在第一个 job 之前恢复
// ---------------------------------------------------------------------------

const TOKEN: &str = "session-resume-contract-token";

struct StubProvider {
    bodies: Arc<Mutex<Vec<String>>>,
}

/// 进程级桩 provider：路由在请求时读 `MEOWCODE_PROVIDERS`，与桌面端启动同一条来源。
fn stub_provider() -> &'static StubProvider {
    static PROVIDER: OnceLock<StubProvider> = OnceLock::new();
    PROVIDER.get_or_init(|| {
        let bodies = Arc::new(Mutex::new(Vec::new()));
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind the stub provider");
        let port = listener.local_addr().expect("stub provider address").port();
        let log = Arc::clone(&bodies);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                let log = Arc::clone(&log);
                std::thread::spawn(move || serve_stub(stream, log));
            }
        });
        let providers = json!([{
            "id": "p",
            "name": "Stub",
            "protocol": "openai-chat-completions",
            "baseUrl": format!("http://127.0.0.1:{port}/v1"),
            "apiKey": "contract-key",
            "model": "m",
            "contextWindow": 128000,
            "maxTokens": 4096,
        }]);
        // 进程级环境：路由在请求时读，和 Node 启动时读的是同一组变量。
        unsafe {
            std::env::set_var("MEOWCODE_PROVIDERS", providers.to_string());
            std::env::set_var("MEOWCODE_PROVIDER_ID", "p");
        }
        StubProvider { bodies }
    })
}

fn serve_stub(mut stream: TcpStream, bodies: Arc<Mutex<Vec<String>>>) {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 8192];
    let head_end = loop {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => return,
            Ok(read) => buffer.extend_from_slice(&chunk[..read]),
        }
        if let Some(index) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            break index;
        }
    };
    let head = String::from_utf8_lossy(&buffer[..head_end]).to_lowercase();
    let length: usize = head
        .lines()
        .find_map(|line| line.strip_prefix("content-length:"))
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or(0);
    while buffer.len() < head_end + 4 + length {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(read) => buffer.extend_from_slice(&chunk[..read]),
        }
    }
    bodies
        .lock()
        .expect("body log mutex")
        .push(String::from_utf8_lossy(&buffer).into_owned());
    let body = {
        let mut text = String::new();
        for frame in text_frames("resumed fine", 36) {
            text.push_str("data: ");
            text.push_str(&frame.to_string());
            text.push_str("\n\n");
        }
        text.push_str("data: [DONE]\n\n");
        text
    };
    let response = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncache-control: no-cache\r\nconnection: close\r\n\r\n{body}"
    );
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
}

/// id / parentId / 时间戳换成位置占位符：生产路径的随机值没法逐字节比，但形状可以。
fn masked(entries: &[Value]) -> Vec<Value> {
    let mut ids = std::collections::HashMap::new();
    for (index, entry) in entries.iter().enumerate() {
        if let Some(id) = entry["id"].as_str() {
            ids.insert(id.to_owned(), format!("<id:{index}>"));
        }
    }
    entries
        .iter()
        .map(|entry| {
            let mut masked = entry.clone();
            if let Some(id) = entry["id"].as_str() {
                masked["id"] = json!(ids.get(id).expect("id 映射缺失"));
            }
            if let Some(parent) = entry["parentId"].as_str() {
                masked["parentId"] = json!(
                    ids.get(parent)
                        .cloned()
                        .unwrap_or_else(|| "<orphan>".to_owned())
                );
            }
            if masked.get("timestamp").is_some() {
                masked["timestamp"] = json!("<time>");
            }
            if masked.get("createdAt").is_some() {
                masked["createdAt"] = json!("<time>");
            }
            if masked["type"] == "session" {
                masked["cwd"] = json!("<root>");
            }
            masked
        })
        .collect()
}

async fn wait_for_turn_complete(hub: &EventHub, session_id: &str) -> Value {
    for _ in 0..600 {
        for frame in hub.subscribe().replay.iter().rev() {
            let text = frame.frame.as_ref();
            let Some(payload) = text.lines().find_map(|line| line.strip_prefix("data: ")) else {
                continue;
            };
            let Ok(event) = serde_json::from_str::<Value>(payload) else {
                continue;
            };
            if event["type"] == "turn_complete" && event["sessionId"] == session_id {
                return event;
            }
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("no turn_complete event for {session_id}");
}

async fn wait_for_completed_turn(path: &Path, turn_id: &str) -> Vec<Value> {
    for _ in 0..600 {
        let current = entries(&read_text(path));
        if current.iter().any(|entry| {
            entry["type"] == "turn_end"
                && entry["turnId"] == turn_id
                && entry["status"] == "completed"
        }) {
            return current;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("no completed turn {turn_id} in {}", path.display());
}

#[tokio::test]
async fn prompt_route_recovers_before_building_the_history() {
    let provider = stub_provider();
    let name = "half-turn-restart";
    let prepared = prepare(name);
    let workspace = prepared.root.join("workspace");
    std::fs::create_dir_all(&workspace).expect("建 workspace 失败");
    // 头部 cwd 用正斜杠：直接拼进 fixture 的 JSON 字符串也能保持合法
    let cwd = workspace.to_string_lossy().replace('\\', "/");
    let before = prepared.before.replace("<root>", &cwd);
    std::fs::write(&prepared.session_file, &before).expect("写 before 失败");
    let sessions = prepared.root.join("sessions");
    std::fs::write(
        sessions.join("state.json"),
        json!({
            "version": 1,
            "lastSessionFile": prepared.session_file.to_string_lossy(),
            "updatedAt": "2026-01-01T00:00:00.000Z",
        })
        .to_string(),
    )
    .expect("写 state.json");

    let app = meow_server::build(&Config {
        token: TOKEN.to_owned(),
        port: 0,
        sessions_dir: sessions.clone(),
        version: "1.7.0".to_owned(),
        workspace: workspace.clone(),
        home_dir: prepared.root.join("home"),
    });
    let request = Request::builder()
        .method("POST")
        .uri("/session/prompt")
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({ "message": "continue after restart" }).to_string(),
        ))
        .expect("build request");
    let response = app.router.clone().oneshot(request).await.expect("router");
    assert_eq!(response.status(), axum::http::StatusCode::ACCEPTED);
    let _ = response.into_body().collect().await;

    let complete = wait_for_turn_complete(&app.state.inner.events, &prepared.session_id).await;
    let turn_id = complete["turnId"].as_str().expect("turnId").to_owned();
    let actual = wait_for_completed_turn(&prepared.session_file, &turn_id).await;

    // 恢复前缀：形状与 Node 录制一致（id / 时间戳换成位置占位符）
    let expected = entries(&prepared.after);
    let recovery_index = actual
        .iter()
        .position(|entry| entry["type"] == "recovery")
        .expect("恢复记录缺失");
    assert_eq!(
        recovery_index + 1,
        expected.len(),
        "{name}: 恢复写入的条目数不一致"
    );
    assert_eq!(
        masked(&actual[..=recovery_index]),
        masked(&expected),
        "{name}: 恢复后的文件形状与录制不一致"
    );

    // 新回合：接在 recovery 之后，正常跑完
    let tail = &actual[recovery_index + 1..];
    let types: Vec<&str> = tail
        .iter()
        .map(|entry| entry["type"].as_str().expect("entry type"))
        .collect();
    assert!(
        types.contains(&"turn_start") && types.contains(&"turn_end"),
        "{name}: 新回合没有落盘：{types:?}"
    );
    // 标题生成是后台异步落盘的，可能跟在 turn_end 之后；找本回合的 turn_end 而不是看最后一条。
    let end = tail
        .iter()
        .rev()
        .find(|entry| entry["type"] == "turn_end" && entry["turnId"] == turn_id.as_str())
        .expect("新回合的 turn_end");
    assert_eq!(end["status"], "completed");

    // 历史是在恢复之后组装的：模型请求里能看到补好的 tool 配对与半截回答
    let bodies = provider.bodies.lock().expect("body log mutex");
    assert!(
        bodies.iter().any(|body| body
            .contains("Tool call not executed: the app was restarted before it completed.")),
        "{name}: 模型请求里没有恢复出的 tool 配对"
    );
    assert!(
        bodies.iter().any(|body| body.contains("half an answer")),
        "{name}: 模型请求里没有恢复出的半截回答"
    );

    assert!(!prepared.partial_file.exists(), "{name}: partial 还在");
    let _ = std::fs::remove_dir_all(&prepared.root);
}

#[test]
fn every_case_in_cases_json_has_a_fixture() {
    let text =
        std::fs::read_to_string(fixture_dir().join("cases.json")).expect("读不到 cases.json");
    let cases: Value = serde_json::from_str(&text).expect("cases.json 不是合法 JSON");
    let names: Vec<&str> = cases["cases"]
        .as_array()
        .expect("cases 不是数组")
        .iter()
        .map(|case| case["name"].as_str().expect("用例缺 name"))
        .collect();
    assert_eq!(names, CASES);
    for name in CASES {
        assert!(
            fixture_dir()
                .join("node")
                .join(format!("{name}.json"))
                .exists(),
            "缺 fixture：{name}"
        );
    }
}
