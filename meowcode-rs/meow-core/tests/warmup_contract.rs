//! 后台预热压缩的契约（`fixtures/warmup/`）：用真实的 `maybe_start_warmup` 重放 Node 录的矩阵。
//!
//! 比什么：
//! - **预热事件**：每一步的 `compaction_warmup` 序列逐字节相等（`started` / `completed` /
//!   `failed` 的 payload 与键序，失败带 `error`）；
//! - **摘要请求**：URL、字节数逐条相等；`recordBody` 用例再比全文（复用前缀 / 专用降级梯 /
//!   辅助 provider 路由都在这里锁死）；
//! - **闸门与状态机**：是否触发、软阈值 ±1、95% 硬闸、连续失败熔断、冷却与探测恢复、
//!   rapid-refill 计数、槽位占用与一次性采纳（`takeReadyWarmup` 的 summary / prefixLength）；
//! - **取消点**：用户中止（请求期间）、换模型、压缩开始、换会话（失败计数归零）。
//!
//! 录制：`node scripts/rust-warmup-contract.mjs record`。
//!
//! 取舍：Node 的预热是挂在回合后的异步任务，Rust 的生成在「用量结算之后、下一轮之前」
//! await 完成；「请求期间被中止」在两侧的可观测量相同（只发 started、槽位作废、不发终态），
//! 夹具因此按「请求期间 aborted」建模（见录制脚本头部的说明）。

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use meow_context::compaction::ContextUsageAnchor;
use meow_core::SessionLog;
use meow_core::compaction_hook::{
    self, COMPACTION_WARMUP_RATIO, WarmupCompaction, WarmupDecision, WarmupGateInput, WarmupSlot,
    WarmupState,
};
use meow_core::turn::TurnHost;
use meow_events::MeowEvent;
use meow_providers::net::{
    ByteStream, Client, HttpRequest, HttpResponse, Transport, TransportError,
};
use meow_session::json::JsValue;
use meow_session::{CreateOptions, SessionStore};
use serde_json::{Value, json};

fn fixture_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("fixtures")
        .join("warmup")
}

fn load_cases() -> Value {
    let text =
        std::fs::read_to_string(fixture_dir().join("cases.json")).expect("读不到 cases.json");
    serde_json::from_str(&text).expect("cases.json 不是合法 JSON")
}

fn load_recorded(name: &str) -> Value {
    let path = fixture_dir().join("node").join(format!("{name}.json"));
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("读不到 {}：{error}", path.display()));
    serde_json::from_str(&text).expect("预热 fixture 不是合法 JSON")
}

/// 与录制脚本同一条填充算法：`<label> xxxx…`（定长单行）。
fn filler(label: &str, chars: usize) -> String {
    let head = format!("{label} ");
    let used = head.chars().count();
    format!("{head}{}", "x".repeat(chars.saturating_sub(used)))
}

fn expand_history(spec: &[Value]) -> Vec<Value> {
    spec.iter()
        .map(|item| {
            if let Some(raw) = item.get("raw") {
                return raw.clone();
            }
            let role = item["role"].as_str().unwrap_or("user");
            let label = item["label"].as_str().unwrap_or("seed");
            let chars = item["chars"].as_u64().unwrap_or(0) as usize;
            json!({ "role": role, "content": filler(label, chars) })
        })
        .collect()
}

/// 录制的摘要响应：SSE 分块与 Node 桩逐字节同形。
#[derive(Debug, Clone)]
enum Recipe {
    Sse(String),
    Status(u16, String),
}

fn sse_bytes(text: &str) -> Vec<u8> {
    let frames = [
        json!({ "choices": [{ "delta": { "role": "assistant", "content": text } }] }),
        json!({ "choices": [{ "delta": {}, "finish_reason": "stop" }] }),
    ];
    let mut body = String::new();
    for frame in &frames {
        body.push_str("data: ");
        body.push_str(&frame.to_string());
        body.push_str("\n\n");
    }
    body.push_str("data: [DONE]\n\n");
    body.into_bytes()
}

struct ReplayTransport {
    queue: Mutex<VecDeque<Recipe>>,
    requests: Mutex<Vec<(String, String)>>,
}

impl ReplayTransport {
    fn new() -> Self {
        Self {
            queue: Mutex::new(VecDeque::new()),
            requests: Mutex::new(Vec::new()),
        }
    }

    fn push(&self, recipe: Recipe) {
        self.queue.lock().expect("queue 锁中毒").push_back(recipe);
    }

    fn take_requests(&self) -> Vec<(String, String)> {
        std::mem::take(&mut *self.requests.lock().expect("requests 锁中毒"))
    }

    /// 闸门没触发时脚本响应会剩下来：与录制脚本一样清掉，别让下一步错位。
    fn clear_queue(&self) {
        self.queue.lock().expect("queue 锁中毒").clear();
    }
}

fn body_stream(bytes: Vec<u8>) -> ByteStream {
    Box::pin(futures_util::stream::once(async move { Ok(bytes) }))
}

impl Transport for ReplayTransport {
    fn send<'a>(
        &'a self,
        request: HttpRequest,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<HttpResponse, TransportError>> + Send + 'a>>
    {
        let url = request.url.clone();
        let body = String::from_utf8_lossy(&request.body).into_owned();
        self.requests
            .lock()
            .expect("requests 锁中毒")
            .push((url, body));
        let recipe = self
            .queue
            .lock()
            .expect("queue 锁中毒")
            .pop_front()
            .expect("脚本响应耗尽：出现了夹具没预期的请求");
        Box::pin(async move {
            Ok(match recipe {
                Recipe::Sse(text) => HttpResponse {
                    status: 200,
                    headers: Vec::new(),
                    body: body_stream(sse_bytes(&text)),
                },
                Recipe::Status(status, body) => HttpResponse {
                    status,
                    headers: Vec::new(),
                    body: body_stream(body.into_bytes()),
                },
            })
        })
    }
}

struct TestHost {
    clock_ms: f64,
    aborted: bool,
    state: WarmupState,
    aux: Option<Value>,
    session_id: String,
    events: Vec<String>,
    transport: Arc<ReplayTransport>,
    uuid: u64,
}

impl TurnHost for TestHost {
    fn emit(&mut self, event: MeowEvent) {
        self.events.push(event.to_json_string());
    }

    fn now_ms(&self) -> f64 {
        self.clock_ms
    }

    fn now_iso(&mut self) -> String {
        meow_session::env::format_iso_millis(self.clock_ms as i64)
    }

    fn next_uuid(&mut self) -> String {
        self.uuid += 1;
        format!("host-uuid-{:04}", self.uuid)
    }

    fn aborted(&self) -> bool {
        self.aborted
    }

    fn client(&self) -> Client {
        Client::with_request_ids(self.transport.clone(), Arc::new(|| "req-warmup".to_owned()))
    }

    fn aux_provider(&self) -> Option<Value> {
        self.aux.clone()
    }

    fn take_ready_warmup(&mut self, session_id: &str) -> Option<WarmupCompaction> {
        self.state.take_ready(session_id)
    }

    fn warmup_gate(&mut self, input: &WarmupGateInput) -> WarmupDecision {
        let clock = self.clock_ms;
        self.state.evaluate(input, &mut || clock)
    }

    fn warmup_begin(&mut self, slot: WarmupSlot) {
        self.state.begin(slot);
    }

    fn warmup_ready(&mut self, summary: String) {
        self.state.mark_ready(summary);
    }

    fn warmup_failed(&mut self) {
        let clock = self.clock_ms;
        self.state.mark_failed(&mut || clock);
    }

    fn warmup_cancel(&mut self) {
        self.state.cancel();
    }

    fn note_compaction(&mut self, now_ms: f64) {
        self.state.note_compaction(now_ms);
    }
}

fn js(message: &Value) -> JsValue {
    JsValue::parse(&message.to_string()).expect("历史消息不是合法 JSON")
}

fn create_store(root: &Path, name: &str, session_id: &str, history: &[Value]) -> SessionStore {
    let options = CreateOptions {
        id: Some(session_id.to_owned()),
        ..CreateOptions::default()
    };
    let mut store = SessionStore::create(
        root.join(format!("{name}.jsonl")),
        root.to_str().expect("临时目录不是 UTF-8"),
        &options,
    )
    .expect("建会话失败");
    for message in history {
        store.append_message(&js(message)).expect("写历史消息失败");
    }
    store.flush().expect("flush 失败");
    store
}

fn recipes_for(step: &Value) -> Vec<Recipe> {
    let kind = step
        .get("warmup")
        .and_then(|warmup| warmup.get("kind"))
        .and_then(Value::as_str);
    match kind {
        Some("summary") => vec![Recipe::Sse(
            step["warmup"]["text"].as_str().unwrap_or("WARM").to_owned(),
        )],
        Some("empty") => vec![Recipe::Sse(String::new())],
        Some("error") => vec![Recipe::Status(
            step["warmup"]["status"].as_u64().unwrap_or(500) as u16,
            step["warmup"]["body"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
        )],
        Some("reuse-reject") => vec![
            Recipe::Status(
                step["warmup"]["status"].as_u64().unwrap_or(400) as u16,
                step["warmup"]["body"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
            ),
            Recipe::Sse(step["warmup"]["text"].as_str().unwrap_or("WARM").to_owned()),
        ],
        // 「请求期间被中止」：响应内容不会被看到（中止分支先返回）。
        Some("hang") => vec![Recipe::Status(
            401,
            "{\"error\":{\"message\":\"aborted\"}}".to_owned(),
        )],
        _ => Vec::new(),
    }
}

fn run_case(name: &str) {
    let cases = load_cases();
    let case = cases["cases"]
        .as_array()
        .expect("cases 不是数组")
        .iter()
        .find(|case| case["name"].as_str() == Some(name))
        .unwrap_or_else(|| panic!("cases.json 里没有 {name} 用例"));
    let recorded = load_recorded(name);
    let expected_steps = recorded["steps"].as_array().expect("steps 不是数组");
    let case_steps = case["steps"].as_array().expect("case.steps 不是数组");
    assert_eq!(
        expected_steps.len(),
        case_steps.len(),
        "{name} 录制步数与用例步数不一致"
    );

    let provider: Value = case["provider"].clone();
    let aux: Option<Value> = case["auxProvider"]
        .as_object()
        .map(|_| case["auxProvider"].clone());
    let system_messages: Vec<Value> = case["systemMessages"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let history = expand_history(
        case["historySpec"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default(),
    );

    let root = std::env::temp_dir().join(format!("meow-warmup-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("建临时目录失败");

    let initial_session = expected_steps[0]["sessionId"]
        .as_str()
        .expect("首步缺 sessionId")
        .to_owned();
    let transport = Arc::new(ReplayTransport::new());
    let mut host = TestHost {
        clock_ms: 1_767_225_600_000.0,
        aborted: false,
        state: WarmupState::default(),
        aux,
        session_id: initial_session.clone(),
        events: Vec::new(),
        transport: transport.clone(),
        uuid: 0,
    };
    let mut store = create_store(&root, "session-0", &initial_session, &history);
    let mut session_seq = 0usize;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("建 tokio runtime 失败");

    for (step, expected) in case_steps.iter().zip(expected_steps) {
        let op = step["op"].as_str().expect("step.op 不是字符串");
        assert_eq!(
            op,
            expected["op"].as_str().unwrap_or_default(),
            "{name} 步序不一致"
        );
        let event_start = host.events.len();
        let request_start = host.requests_len();
        let notes_start = count_notes(&store);
        assert_eq!(
            host.session_id,
            expected["sessionId"].as_str().unwrap_or_default(),
            "{name} 当前会话 id 与录制不一致"
        );

        match op {
            "usage" => {
                let prompt = step["prompt"].as_str().unwrap_or("do it");
                let response = step["response"].as_str().unwrap_or("r1");
                {
                    let mut log = SessionLog::new(&mut store);
                    log.store_mut()
                        .append_message(&js(&json!({ "role": "user", "content": prompt })))
                        .expect("写用户消息失败");
                    log.store_mut()
                        .append_message(&js(&json!({ "role": "assistant", "content": response })))
                        .expect("写助手消息失败");
                    log.flush().expect("flush 失败");
                }
                for recipe in recipes_for(step) {
                    transport.push(recipe);
                }
                let input = step["input"].as_f64().expect("usage.input 不是数字");
                let effective_len =
                    compaction_hook::effective_messages(store.entries()).len() as f64;
                let kind = step["warmup"]["kind"].as_str().unwrap_or_default();
                host.aborted = kind == "hang";
                let session_id = host.session_id.clone();
                let attempt = compaction_hook::WarmupAttempt {
                    session_id: &session_id,
                    provider: &provider,
                    aux_provider: host.aux.clone(),
                    tools: &[],
                    system_messages: &system_messages,
                    turn_id: Some("turn-warmup"),
                    anchor: Some(ContextUsageAnchor {
                        input_tokens: input,
                        message_count: effective_len,
                    }),
                    ratio: COMPACTION_WARMUP_RATIO,
                };
                let mut log = SessionLog::new(&mut store);
                let outcome = runtime.block_on(compaction_hook::maybe_start_warmup(
                    &mut host, &mut log, &attempt,
                ));
                transport.clear_queue();
                host.aborted = false;
                assert_eq!(
                    outcome_phase(&outcome),
                    expected_phase(expected, kind),
                    "{name}（{op}）预热结果与录制不一致：{outcome:?}"
                );
            }
            "advance" => {
                host.clock_ms += step["ms"].as_f64().expect("advance.ms 不是数字");
            }
            "cancel" => {
                // abort / set-model / close-session 都走 `cancelWarmupCompaction`。
                host.warmup_cancel();
            }
            "new-session" => {
                host.warmup_cancel();
                host.state = WarmupState::default();
                session_seq += 1;
                host.session_id = expected["nextSessionId"]
                    .as_str()
                    .expect("new-session 缺 nextSessionId")
                    .to_owned();
                store = create_store(
                    &root,
                    &format!("session-{session_seq}"),
                    &host.session_id,
                    &history,
                );
            }
            "compact" => {
                transport.push(Recipe::Sse(
                    step["summary"].as_str().unwrap_or("MANUAL").to_owned(),
                ));
                let effective = compaction_hook::effective_messages(store.entries());
                let mut messages = system_messages.clone();
                messages.extend(effective);
                let session_id = host.session_id.clone();
                let request = compaction_hook::CompactionRequest {
                    session_id: &session_id,
                    turn_id: Some("turn-warmup"),
                    provider: &provider,
                    tools: &[],
                    system_messages: &system_messages,
                    messages: &messages,
                    reason: "manual",
                    allow_emergency: false,
                };
                let mut log = SessionLog::new(&mut store);
                runtime
                    .block_on(compaction_hook::perform(&mut host, &mut log, request))
                    .expect("手动压缩失败");
                // Node 的 commitCompaction 还会补「已碰文件清单」等 context note（Rust 没接，
                // 见模块头「未接的部分」）：夹具把录到的额外注记带过来，保证后续预热输入一致。
                for note in expected["extraNotes"]
                    .as_array()
                    .map(Vec::as_slice)
                    .unwrap_or_default()
                {
                    let text = note.as_str().expect("extraNotes 不是字符串");
                    log.store_mut()
                        .append_context_note(text, "plan")
                        .expect("写压缩注记失败");
                }
                log.flush().expect("flush 失败");
            }
            "take" => {
                let session_id = host.session_id.clone();
                let taken = host.take_ready_warmup(&session_id);
                let expected_taken = &expected["taken"];
                if expected_taken.is_null() {
                    assert!(taken.is_none(), "{name}（take）应取不到预热");
                } else {
                    let taken = taken.unwrap_or_else(|| panic!("{name}（take）应有预热可采纳"));
                    assert_eq!(
                        taken.summary,
                        expected_taken["summary"].as_str().unwrap_or_default(),
                        "{name}（take）摘要不一致"
                    );
                    assert_eq!(
                        taken.prefix_length as f64,
                        expected_taken["prefixLength"].as_f64().unwrap_or(-1.0),
                        "{name}（take）prefixLength 不一致"
                    );
                }
            }
            other => panic!("未知步骤：{other}"),
        }

        // ---- 预热事件逐字节 ----
        let actual_events: Vec<String> = host.events[event_start..]
            .iter()
            .filter(|event| event.starts_with("{\"type\":\"compaction_warmup\""))
            .cloned()
            .collect();
        let expected_events: Vec<String> = expected["events"]
            .as_array()
            .expect("events 不是数组")
            .iter()
            .map(|event| event.as_str().expect("事件不是字符串").to_owned())
            .collect();
        assert_eq!(
            actual_events, expected_events,
            "{name}（{op}）compaction_warmup 事件序列不一致"
        );

        // ---- 摘要请求（URL / 字节数 / 全文） ----
        let requests = transport.take_requests();
        let expected_requests = expected["requests"].as_array().expect("requests 不是数组");
        let start = request_start;
        assert_eq!(
            requests.len(),
            expected_requests.len(),
            "{name}（{op}）摘要请求条数不一致（累计 {start}）"
        );
        for (index, (url, body)) in requests.iter().enumerate() {
            let want = &expected_requests[index];
            assert_eq!(
                url,
                want["url"].as_str().unwrap_or_default(),
                "{name}（{op}）第 {index} 条 URL"
            );
            assert_eq!(
                body.len() as f64,
                want["bytes"].as_f64().unwrap_or(-1.0),
                "{name}（{op}）第 {index} 条请求字节数"
            );
            if let Some(expected_body) = want["body"].as_str() {
                if body != expected_body {
                    let offset = body
                        .bytes()
                        .zip(expected_body.bytes())
                        .position(|(left, right)| left != right)
                        .unwrap_or(body.len().min(expected_body.len()));
                    let from = offset.saturating_sub(120);
                    panic!(
                        "{name}（{op}）第 {index} 条请求体不一致（偏移 {offset}）\n实际: {}\n期望: {}",
                        &body[from..body.len().min(offset + 240)],
                        &expected_body[from..expected_body.len().min(offset + 240)],
                    );
                }
            }
        }

        // ---- rapid-refill 提醒：usage 步的 context_note 增量 ----
        if op == "usage" {
            let notes = count_notes(&store) - notes_start;
            assert_eq!(
                notes as f64,
                expected["notes"].as_f64().unwrap_or(-1.0),
                "{name}（{op}）rapid-refill 注记条数不一致"
            );
        }
    }

    let _ = std::fs::remove_dir_all(&root);
}

fn count_notes(store: &SessionStore) -> usize {
    store
        .entries()
        .iter()
        .filter(|entry| {
            entry
                .get("type")
                .and_then(JsValue::as_string)
                .is_some_and(|kind| kind.to_utf8().as_deref() == Some("context_note"))
        })
        .count()
}

impl TestHost {
    fn requests_len(&self) -> usize {
        self.transport
            .requests
            .lock()
            .expect("requests 锁中毒")
            .len()
    }
}

fn outcome_phase(outcome: &compaction_hook::WarmupOutcome) -> &'static str {
    use compaction_hook::WarmupOutcome;
    match outcome {
        WarmupOutcome::Skipped(_) => "skipped",
        WarmupOutcome::RapidRefill => "rapid-refill",
        WarmupOutcome::Completed => "completed",
        WarmupOutcome::Failed(_) => "failed",
        WarmupOutcome::Aborted => "aborted",
    }
}

/// 从录制的每一步反推期望的预热结局。
fn expected_phase(expected: &Value, kind: &str) -> &'static str {
    if kind == "hang" {
        return "aborted";
    }
    let events = expected["events"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    for event in events {
        let text = event.as_str().unwrap_or_default();
        if text.contains("\"phase\":\"completed\"") {
            return "completed";
        }
        if text.contains("\"phase\":\"failed\"") {
            return "failed";
        }
    }
    if expected["notes"].as_f64().unwrap_or(0.0) > 0.0 {
        return "rapid-refill";
    }
    if events.is_empty() {
        "skipped"
    } else {
        "aborted"
    }
}

fn case_names() -> Vec<String> {
    load_cases()["cases"]
        .as_array()
        .expect("cases 不是数组")
        .iter()
        .map(|case| case["name"].as_str().unwrap_or_default().to_owned())
        .collect()
}

#[test]
fn warmup_contract_replays_every_case() {
    let names = case_names();
    assert!(
        names.len() >= 80,
        "预热矩阵至少要 80 个用例，实际 {}",
        names.len()
    );
    for name in names {
        run_case(&name);
    }
}
