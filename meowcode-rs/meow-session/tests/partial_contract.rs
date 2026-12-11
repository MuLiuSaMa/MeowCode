//! partial 检查点契约（`fixtures/partial/`）：把 Node 录下的落盘序列原样重放。
//!
//! 比什么：
//! - **原文逐字节**：每次 `writePartial` 落盘的 JSON 与记录一致（键序、截断、`updatedAt`）；
//! - **顺序与路径**：写 / 删的先后、`.partial/<会话 id>.json` 的位置、tmp 文件名的 uuid 后缀；
//! - **消耗**：每次写恰好消耗一个 `randomUUID()`（tmp 后缀）与一个 `new Date()`（`updatedAt`）——
//!   录制的队列必须恰好用尽，多一个少一个都会在断言里炸出来。
//!
//! 这些是 `src/agent/session-store.ts` 的 `writePartial`（:1733）/ `clearPartial`（:1765）。
//! 回合级接线（谁在什么时候调它）由 `meow-core/tests/partial_contract.rs` 用同一个 fixture 钉。

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use meow_session::env::{Clock, IdSource};
use meow_session::{CreateOptions, PartialObserver, SessionStore, StoreEnv};
use serde_json::Value;

fn fixture_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("fixtures")
        .join("partial")
}

fn cases() -> Vec<Value> {
    let text =
        std::fs::read_to_string(fixture_dir().join("cases.json")).expect("读不到 cases.json");
    let value: Value = serde_json::from_str(&text).expect("cases.json 不是合法 JSON");
    value["cases"].as_array().cloned().expect("cases 不是数组")
}

fn recorded(name: &str) -> Value {
    let path = fixture_dir().join("node").join(format!("{name}.json"));
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("读不到 {}：{error}", path.display()));
    serde_json::from_str(&text).expect("partial fixture 不是合法 JSON")
}

struct ScriptedIds {
    queue: VecDeque<String>,
}

impl IdSource for ScriptedIds {
    fn next_uuid(&mut self) -> String {
        self.queue
            .pop_front()
            .expect("uuid 队列耗尽：写路径多消耗了一个 randomUUID()")
    }
}

struct ScriptedClock {
    queue: VecDeque<String>,
}

impl Clock for ScriptedClock {
    fn now_iso(&mut self) -> String {
        self.queue
            .pop_front()
            .expect("时间戳队列耗尽：写路径多消耗了一个 new Date()")
    }
}

#[derive(Default)]
struct Recorder {
    ops: Mutex<Vec<(String, String, String)>>,
}

impl PartialObserver for Recorder {
    fn wrote(&self, path: &Path, bytes: &[u8]) {
        self.ops.lock().expect("recorder 锁中毒").push((
            "write".to_owned(),
            path.display().to_string(),
            String::from_utf8_lossy(bytes).into_owned(),
        ));
    }

    fn removed(&self, path: &Path) {
        self.ops.lock().expect("recorder 锁中毒").push((
            "remove".to_owned(),
            path.display().to_string(),
            String::new(),
        ));
    }
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("meow-partial-store-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("建临时目录失败");
    dir
}

fn normalize(root: &Path, text: &str) -> String {
    let raw = root.display().to_string();
    let escaped = raw.replace('\\', "\\\\");
    text.split(&escaped)
        .collect::<Vec<_>>()
        .join("<root>")
        .split(&raw)
        .collect::<Vec<_>>()
        .join("<root>")
        .split(&std::process::id().to_string())
        .collect::<Vec<_>>()
        .join("<pid>")
}

#[test]
fn partial_files_match_recorded_bytes_and_order() {
    for case in cases() {
        let name = case["name"].as_str().expect("用例缺 name");
        let fixture = recorded(name);
        let ops = fixture["partialOps"]
            .as_array()
            .expect("partialOps 不是数组");

        let header: Value = serde_json::from_str(
            fixture["sessionFile"]
                .as_str()
                .expect("sessionFile 不是字符串")
                .lines()
                .next()
                .expect("会话文件是空的"),
        )
        .expect("头部行不是合法 JSON");
        let session_id = header["id"].as_str().expect("头部缺 id").to_owned();
        let created_at = header["createdAt"]
            .as_str()
            .expect("头部缺 createdAt")
            .to_owned();

        // 录制的写序列反推出「存储层该消耗的 id / 时间戳」：创建一次 + 每次写各一个
        let mut ids: VecDeque<String> = VecDeque::from([session_id]);
        let mut dates: VecDeque<String> = VecDeque::from([created_at]);
        for op in ops {
            if op["op"] != "write" {
                continue;
            }
            let payload: Value =
                serde_json::from_str(op["content"].as_str().expect("write 缺 content"))
                    .expect("partial 原文不是合法 JSON");
            dates.push_back(
                payload["updatedAt"]
                    .as_str()
                    .expect("partial 缺 updatedAt")
                    .to_owned(),
            );
            let tmp = op["tmp"].as_str().expect("write 缺 tmp");
            let suffix = Path::new(tmp)
                .file_name()
                .and_then(|name| name.to_str())
                .and_then(|name| name.strip_suffix(".tmp"))
                .and_then(|name| name.rsplit('.').next())
                .expect("tmp 文件名读不出 uuid 后缀");
            ids.push_back(format!("{suffix}-0000-4000-8000-000000000000"));
        }

        let root = temp_dir(name);
        let sessions = root.join("sessions");
        std::fs::create_dir_all(&sessions).expect("建 sessions 目录失败");
        let mut store = SessionStore::create_with(
            sessions.join("session.jsonl"),
            root.to_str().expect("临时目录不是 UTF-8"),
            &CreateOptions::default(),
            StoreEnv::new(
                Box::new(ScriptedIds { queue: ids }),
                Box::new(ScriptedClock { queue: dates }),
            ),
        )
        .expect("建会话失败");
        let recorder = Arc::new(Recorder::default());
        store.set_partial_observer(recorder.clone());

        for op in ops {
            match op["op"].as_str().expect("op 缺 op") {
                "write" => {
                    let payload: Value =
                        serde_json::from_str(op["content"].as_str().expect("write 缺 content"))
                            .expect("partial 原文不是合法 JSON");
                    let mut input = serde_json::Map::new();
                    input.insert("turnId".to_owned(), payload["turnId"].clone());
                    input.insert("round".to_owned(), payload["round"].clone());
                    input.insert("content".to_owned(), payload["content"].clone());
                    if let Some(reasoning) = payload.get("reasoning") {
                        input.insert("reasoning".to_owned(), reasoning.clone());
                    }
                    let input =
                        meow_session::json::JsValue::parse(&Value::Object(input).to_string())
                            .expect("input 解析失败");
                    store.write_partial(&input).expect("writePartial 失败");

                    // 回读：readPartial 必须拿到刚写下的同一份原文
                    let back = store
                        .read_partial()
                        .expect("readPartial 读不到刚写的检查点");
                    assert_eq!(
                        back.stringify().as_deref(),
                        op["content"].as_str(),
                        "{name} readPartial 回读不一致"
                    );
                }
                "remove" => store.clear_partial().expect("clearPartial 失败"),
                other => panic!("未知 op：{other}"),
            }
        }

        let captured = recorder.ops.lock().expect("recorder 锁中毒").clone();
        assert_eq!(captured.len(), ops.len(), "{name} 落盘操作条数不一致");
        for (index, op) in ops.iter().enumerate() {
            let (kind, path, content) = &captured[index];
            assert_eq!(
                kind,
                op["op"].as_str().unwrap_or_default(),
                "{name} 第 {index} 条操作类型"
            );
            assert_eq!(
                normalize(&root, path),
                op["path"].as_str().unwrap_or_default(),
                "{name} 第 {index} 条路径"
            );
            if kind == "write" {
                assert_eq!(
                    content,
                    op["content"].as_str().unwrap_or_default(),
                    "{name} 第 {index} 条原文"
                );
                let tmp = op["tmp"].as_str().unwrap_or_default();
                let suffix = Path::new(tmp)
                    .file_name()
                    .and_then(|name| name.to_str())
                    .and_then(|name| name.strip_suffix(".tmp"))
                    .and_then(|name| name.rsplit('.').next())
                    .unwrap_or_default();
                assert!(!suffix.is_empty(), "{name} 第 {index} 条没记到 tmp 后缀");
            }
        }

        // 清掉之后 `.partial/` 目录还在、里面是空的（Node 只 unlink 文件）
        let partial_dir = sessions.join(".partial");
        assert!(partial_dir.is_dir(), "{name} 收尾后 .partial 目录不见了");
        let leftovers: Vec<String> = std::fs::read_dir(&partial_dir)
            .expect("读 .partial 失败")
            .map(|entry| {
                entry
                    .expect("读目录项失败")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        assert!(
            leftovers.is_empty(),
            "{name} 收尾后 .partial 还有文件：{leftovers:?}"
        );

        let _ = std::fs::remove_dir_all(&root);
    }
}
