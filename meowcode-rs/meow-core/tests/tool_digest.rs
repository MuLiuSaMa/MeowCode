//! 工具纪要（stage 2）的端到端行为：挑选 → 请求体 → 纪要落账 → 消息改写。
//!
//! 契约来源是 Node 的 `summarizeToolOutputs`（`src/agent/compaction.ts:373`）：
//! 纯函数部分（选段 / 拼 items / 解析回复）已在 `meow-context` 的契约里逐字节对齐，
//! 这里补的是模型调用、`source: "compaction"` 的用量落账与 `tool_digest` 条目。

use std::collections::VecDeque;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use meow_core::SessionLog;
use meow_core::escalation;
use meow_core::turn::TurnHost;
use meow_events::MeowEvent;
use meow_providers::net::{
    ByteStream, Client, HttpRequest, HttpResponse, Transport, TransportError,
};
use meow_session::env::{Clock, IdSource};
use meow_session::{CreateOptions, SessionStore, StoreEnv};
use serde_json::{Value, json};

struct ScriptedIds {
    queue: VecDeque<String>,
}

impl IdSource for ScriptedIds {
    fn next_uuid(&mut self) -> String {
        self.queue.pop_front().unwrap_or_else(|| "u".to_owned())
    }
}

struct ScriptedClock {
    dates: VecDeque<String>,
}

impl Clock for ScriptedClock {
    fn now_iso(&mut self) -> String {
        self.dates
            .pop_front()
            .unwrap_or_else(|| "2026-01-01T00:00:00.000Z".to_owned())
    }
}

struct ReplyTransport {
    body: String,
    requests: Mutex<Vec<String>>,
}

impl Transport for ReplyTransport {
    fn send<'a>(
        &'a self,
        request: HttpRequest,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<HttpResponse, TransportError>> + Send + 'a>>
    {
        self.requests
            .lock()
            .expect("requests 锁中毒")
            .push(String::from_utf8_lossy(&request.body).into_owned());
        let bytes = self.body.clone().into_bytes();
        let stream: ByteStream = Box::pin(futures_util::stream::once(async move { Ok(bytes) }));
        Box::pin(async move {
            Ok(HttpResponse {
                status: 200,
                headers: Vec::new(),
                body: stream,
            })
        })
    }
}

struct TestHost {
    client: Client,
}

impl TurnHost for TestHost {
    fn emit(&mut self, _event: MeowEvent) {}
    fn now_ms(&self) -> f64 {
        0.0
    }
    fn now_iso(&mut self) -> String {
        "2026-01-01T00:00:00.000Z".to_owned()
    }
    fn next_uuid(&mut self) -> String {
        "00000000-0000-4000-8000-000000000000".to_owned()
    }
    fn client(&self) -> Client {
        self.client.clone()
    }
}

fn sse(frames: &[Value]) -> String {
    let mut text = String::new();
    for frame in frames {
        text.push_str("data: ");
        text.push_str(&frame.to_string());
        text.push_str("\n\n");
    }
    text.push_str("data: [DONE]\n\n");
    text
}

fn tool_pair(call_id: &str, content: &str) -> Vec<Value> {
    vec![
        json!({
            "role": "assistant",
            "content": "",
            "tool_calls": [{
                "id": call_id,
                "type": "function",
                "function": { "name": "run_command", "arguments": "{}" },
            }],
        }),
        json!({
            "role": "tool",
            "tool_call_id": call_id,
            "name": "run_command",
            "content": content,
        }),
    ]
}

#[tokio::test]
async fn stage_two_summarizes_old_tool_outputs_and_persists_digests() {
    let long = "log line ".repeat(80);
    let mut messages = vec![json!({ "role": "user", "content": "start" })];
    messages.extend(tool_pair("call_1", &long));
    messages.push(json!({ "role": "user", "content": "next" }));
    messages.extend(tool_pair("call_2", &long));
    messages.push(json!({ "role": "user", "content": "again" }));
    messages.extend(tool_pair("call_3", &long));
    messages.push(json!({ "role": "user", "content": "finally" }));

    let reply = sse(&[
        json!({ "choices": [{ "delta": { "role": "assistant", "content": "call_1: ran the build\n" } }] }),
        json!({ "choices": [{ "delta": { "content": "call_2: 3 files changed\n" } }] }),
        json!({
            "choices": [{ "delta": {}, "finish_reason": "stop" }],
            "usage": { "prompt_tokens": 120, "completion_tokens": 12, "total_tokens": 132 },
        }),
    ]);
    let transport = Arc::new(ReplyTransport {
        body: reply,
        requests: Mutex::new(Vec::new()),
    });
    let client = Client::with_request_ids(transport.clone(), Arc::new(|| "req-digest".to_owned()));

    let root = std::env::temp_dir().join(format!("meow-core-digest-{}", std::process::id()));
    let workspace = root.join("workspace");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&workspace).expect("建临时目录失败");
    let session_path = root.join("sessions").join("digest.jsonl");
    std::fs::create_dir_all(session_path.parent().unwrap()).expect("建 sessions 目录失败");
    let mut store = SessionStore::create_with(
        &session_path,
        workspace.to_str().unwrap(),
        &CreateOptions::default(),
        StoreEnv::new(
            Box::new(ScriptedIds {
                queue: VecDeque::from([
                    "00000000-0000-4000-8000-000000000000".to_owned(),
                    "00000001-0000-4000-8000-000000000000".to_owned(),
                    "00000002-0000-4000-8000-000000000000".to_owned(),
                ]),
            }),
            Box::new(ScriptedClock {
                dates: VecDeque::from(vec![
                    "2026-01-01T00:00:01.000Z".to_owned(),
                    "2026-01-01T00:00:02.000Z".to_owned(),
                    "2026-01-01T00:00:03.000Z".to_owned(),
                    "2026-01-01T00:00:04.000Z".to_owned(),
                ]),
            }),
        ),
    )
    .expect("建会话失败");

    let provider = json!({
        "id": "p",
        "name": "P",
        "protocol": "openai-chat-completions",
        "baseUrl": "http://localhost/v1",
        "apiKey": "contract-key",
        "model": "m",
        "contextWindow": 128000,
        "maxTokens": 4096,
    });

    let mut host = TestHost {
        client: client.clone(),
    };
    let mut log = SessionLog::new(&mut store);
    let outcome = escalation::digest(&mut host, &mut log, &provider, &messages)
        .await
        .expect("stage 2 should produce digests");

    assert_eq!(outcome.stage, 2);
    // 最近一个单元（call_3 那对）不参与纪要；call_1 / call_2 都换成模型给的纪要。
    let tool_contents: Vec<Option<&str>> = outcome
        .messages
        .iter()
        .filter(|message| message["role"] == "tool")
        .map(|message| message["content"].as_str())
        .collect();
    assert_eq!(tool_contents[0], Some("[summarized] ran the build"));
    assert_eq!(tool_contents[1], Some("[summarized] 3 files changed"));
    assert_eq!(tool_contents[2], Some(long.as_str()));

    // 请求体：system 是纪要提示词，user 是逐条 items
    let bodies = transport.requests.lock().unwrap().clone();
    assert_eq!(bodies.len(), 1);
    let body: Value = serde_json::from_str(&bodies[0]).expect("请求体是 JSON");
    assert_eq!(body["model"], "m");
    assert_eq!(body["max_tokens"], 2048);
    let sent: Vec<&Value> = body["messages"].as_array().unwrap().iter().collect();
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0]["role"], "system");
    assert!(
        sent[0]["content"]
            .as_str()
            .unwrap()
            .starts_with("You compress tool outputs for a coding agent")
    );
    assert!(
        sent[1]["content"]
            .as_str()
            .unwrap()
            .starts_with("#call_1 run_command\n")
    );
    assert!(
        !body["messages"].to_string().contains("call_3"),
        "保留段不进请求"
    );

    // 会话落了两条记录：compaction 用量 + tool_digest
    let entries: Vec<Value> = log
        .store()
        .entries()
        .iter()
        .filter_map(|entry| entry.stringify())
        .filter_map(|text| serde_json::from_str::<Value>(&text).ok())
        .collect();
    let usage = entries
        .iter()
        .find(|entry| entry["type"] == "usage")
        .expect("缺 compaction 用量条目");
    assert_eq!(usage["source"], "compaction");
    assert_eq!(usage["providerId"], "p");
    assert_eq!(usage["model"], "m");
    let digest = entries
        .iter()
        .find(|entry| entry["type"] == "tool_digest")
        .expect("缺 tool_digest 条目");
    assert_eq!(
        digest["digests"],
        json!([
            { "callId": "call_1", "digest": "ran the build" },
            { "callId": "call_2", "digest": "3 files changed" },
        ])
    );
    let _ = std::fs::remove_dir_all(&root);
}
