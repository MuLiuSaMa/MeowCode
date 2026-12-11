//! `SessionLog` 的键序契约：重放 `fixtures/turn/` 里录下的条目，整份会话文件逐字节比。
//!
//! 这里**不跑回合循环**——只验证「写入口」的形状：键序、可选字段、label 折叠、条目链。
//! 回合级行为（什么时候写哪一条）由 `tests/turn_contract.rs` 的事件契约覆盖。
//!
//! `read-tool` 用例多一条 `session_settings`（那是 `setApprovalMode` 写的，不属于
//! `SessionLog`），测试里单独用 `append_session_settings` 复现。`approval` 用例的
//! 审批条目要等审批出口接上（见 `turn.rs` 的范围说明）。
//!
//! id 与时间戳的队列**从 fixture 里按条目顺序反推**，不手抄：文件里的每一行就是一次写入，
//! 行 id 的前 8 位十进制就是 `randomUUID()` 的计数器，所以顺序天然对齐。

use std::collections::VecDeque;
use std::path::PathBuf;

use meow_core::{SessionLog, TurnStartInput};
use meow_session::env::{Clock, IdSource};
use meow_session::json::JsValue;
use meow_session::{CreateOptions, SessionStore, StoreEnv};
use serde_json::Value;

const ROOT_PLACEHOLDER: &str = "<root>";

fn fixture_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("fixtures")
        .join("turn")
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
    serde_json::from_str(&text).expect("回合 fixture 不是合法 JSON")
}

struct ScriptedIds {
    queue: VecDeque<String>,
}

impl IdSource for ScriptedIds {
    fn next_uuid(&mut self) -> String {
        self.queue.pop_front().expect("uuid 队列耗尽")
    }
}

struct ScriptedClock {
    dates: VecDeque<String>,
}

impl Clock for ScriptedClock {
    fn now_iso(&mut self) -> String {
        self.dates.pop_front().expect("日期队列耗尽")
    }
}

fn entries(recorded: &Value) -> Vec<Value> {
    recorded["sessionFile"]
        .as_str()
        .expect("sessionFile 不是字符串")
        .lines()
        .map(|line| serde_json::from_str(line).expect("会话行不是合法 JSON"))
        .collect()
}

fn find_entry<'a>(entries: &'a [Value], kind: &str) -> &'a Value {
    entries
        .iter()
        .find(|entry| entry["type"].as_str() == Some(kind))
        .unwrap_or_else(|| panic!("fixture 里没有 {kind} 条目"))
}

/// 去掉 `type` / `id` / `parentId` / `timestamp` 四个由 store 负责的键。
fn payload(entry: &Value) -> JsValue {
    // preserve_order 下 `Map::remove` 是 swap_remove（会把最后一个键挪过来），必须重建
    let source = entry.as_object().expect("条目不是对象");
    let mut object = serde_json::Map::new();
    for (key, value) in source {
        if matches!(key.as_str(), "type" | "id" | "parentId" | "timestamp") {
            continue;
        }
        object.insert(key.clone(), value.clone());
    }
    JsValue::parse(&Value::Object(object).to_string()).expect("payload 解析失败")
}

fn js(value: &Value) -> JsValue {
    JsValue::parse(&value.to_string()).expect("JSON 解析失败")
}

fn replay(name: &str) -> String {
    let cases = load_cases();
    assert!(
        cases["cases"]
            .as_array()
            .expect("cases 不是数组")
            .iter()
            .any(|case| case["name"].as_str() == Some(name)),
        "cases.json 里没有 {name} 用例"
    );
    let recorded = load_recorded(name);
    let entries = entries(&recorded);

    // 写序列 = 文件里的行序：id 与时间戳都按这个顺序消耗
    let mut ids: VecDeque<String> = VecDeque::new();
    let mut dates: VecDeque<String> = VecDeque::new();
    for entry in &entries {
        ids.push_back(entry["id"].as_str().expect("条目缺 id").to_owned());
        dates.push_back(
            entry["timestamp"]
                .as_str()
                .or_else(|| entry["createdAt"].as_str())
                .expect("条目缺 timestamp")
                .to_owned(),
        );
    }

    let root = std::env::temp_dir().join(format!("meow-session-log-{name}-{}", std::process::id()));
    let workspace = root.join("workspace");
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&workspace).expect("建临时目录失败");
    let session_path = root.join("sessions").join("turn.jsonl");
    std::fs::create_dir_all(session_path.parent().unwrap()).expect("建 sessions 目录失败");

    let mut store = SessionStore::create_with(
        &session_path,
        workspace.to_str().unwrap(),
        &CreateOptions::default(),
        StoreEnv::new(
            Box::new(ScriptedIds { queue: ids }),
            Box::new(ScriptedClock { dates }),
        ),
    )
    .expect("建会话失败");

    let settings = entries
        .iter()
        .find(|entry| entry["type"].as_str() == Some("session_settings"));
    if let Some(settings) = settings {
        store
            .append_session_settings(&payload(settings))
            .expect("写 session_settings 失败");
    }

    let title = find_entry(&entries, "title");
    store
        .append_title(title["title"].as_str().unwrap_or_default())
        .expect("写标题失败");

    let turn_start = find_entry(&entries, "turn_start");
    let turn_id = turn_start["turnId"].as_str().expect("turn_start 缺 turnId");
    let prompt = turn_start["text"].as_str().expect("turn_start 缺 text");

    let mut log = SessionLog::new(&mut store);
    let checkpoint = log.checkpoint(turn_id, prompt).expect("写 checkpoint 失败");
    assert_eq!(
        checkpoint.id,
        find_entry(&entries, "checkpoint")["id"]
            .as_str()
            .unwrap_or_default(),
        "checkpoint id 与 fixture 不一致"
    );

    log.turn_start(&TurnStartInput {
        turn_id,
        text: turn_start["text"].as_str(),
        queued_id: turn_start["queueId"].as_str(),
        provider_id: turn_start["providerId"].as_str().unwrap_or_default(),
        model: turn_start["model"].as_str().unwrap_or_default(),
        approval_mode: turn_start["approvalMode"].as_str().unwrap_or_default(),
    })
    .expect("写 turn_start 失败");
    log.user_message(prompt).expect("写用户消息失败");

    for entry in &entries {
        match entry["type"].as_str().unwrap_or_default() {
            "session" | "session_settings" | "title" | "checkpoint" | "turn_start" => {}
            "message" => {
                let message = &entry["message"];
                match message["role"].as_str().unwrap_or_default() {
                    "user" => {}
                    "tool" => log
                        .tool_message(
                            message["content"].as_str().unwrap_or_default(),
                            message["tool_call_id"].as_str().unwrap_or_default(),
                            message["name"].as_str().unwrap_or_default(),
                        )
                        .expect("写工具消息失败"),
                    _ => log
                        .assistant_message(&js(message))
                        .expect("写 assistant 消息失败"),
                }
            }
            "tool_call_started" => log
                .tool_call_started(
                    entry["turnId"].as_str().unwrap_or_default(),
                    entry["callId"].as_str().unwrap_or_default(),
                    entry["tool"].as_str().unwrap_or_default(),
                    &js(&entry["input"]),
                )
                .expect("写 tool_call_started 失败"),
            "usage" => log.usage(&payload(entry)).expect("写 usage 失败"),
            "metrics" => log.metrics(&payload(entry)).expect("写 metrics 失败"),
            "turn_end" => log
                .turn_end(
                    entry["turnId"].as_str().unwrap_or_default(),
                    entry["status"].as_str().unwrap_or_default(),
                    entry["error"].as_str(),
                )
                .expect("写 turn_end 失败"),
            other => panic!("未知条目类型 {other}"),
        }
    }
    log.flush().expect("flush 失败");

    let text = std::fs::read_to_string(&session_path).expect("读会话文件失败");
    let raw = root.display().to_string();
    let escaped = raw.replace('\\', "\\\\");
    let normalized = text
        .split(&escaped)
        .collect::<Vec<_>>()
        .join(ROOT_PLACEHOLDER)
        .split(&raw)
        .collect::<Vec<_>>()
        .join(ROOT_PLACEHOLDER);
    let _ = std::fs::remove_dir_all(&root);
    normalized
}

fn assert_matches(name: &str) {
    let recorded = load_recorded(name);
    let expected = recorded["sessionFile"].as_str().unwrap_or_default();
    let actual = replay(name);
    if actual != expected {
        let expected_lines: Vec<&str> = expected.lines().collect();
        let actual_lines: Vec<&str> = actual.lines().collect();
        for (index, line) in expected_lines.iter().enumerate() {
            let got = actual_lines.get(index).copied().unwrap_or("<缺行>");
            if got != *line {
                let difference = line
                    .char_indices()
                    .zip(got.char_indices())
                    .find(|((_, left), (_, right))| left != right)
                    .map(|((index, _), _)| index)
                    .unwrap_or_else(|| line.len().min(got.len()));
                panic!(
                    "{name} 第 {} 行不一致（首个差异字节 {difference}）\n期望: {line}\n实际: {got}",
                    index + 1
                );
            }
        }
        panic!(
            "{name} 行数不一致：期望 {} 行，实际 {}",
            expected_lines.len(),
            actual_lines.len()
        );
    }
}

#[test]
fn text_turn_session_file_matches() {
    assert_matches("text");
}

#[test]
fn tool_turn_session_file_matches() {
    assert_matches("read-tool");
}

// `approval` 用例的会话文件里还有 `approval_requested` / `approval` / `file_change` 三条，
// 它们由审批流程写（`TurnHost` 还没有审批出口），不在 `SessionLog` 的契约范围内。

/// 占位符必须真的出现在 fixture 里：否则上面的比对会把本机临时路径当成契约的一部分。
#[test]
fn fixtures_use_root_placeholder() {
    for name in ["text", "read-tool", "approval"] {
        let recorded = load_recorded(name);
        let text = recorded["sessionFile"].as_str().unwrap_or_default();
        assert!(
            text.contains(ROOT_PLACEHOLDER),
            "{name} 的会话文件没有 <root> 占位符"
        );
        assert!(!text.contains("AppData"), "{name} 的会话文件泄漏了本机路径");
    }
}
