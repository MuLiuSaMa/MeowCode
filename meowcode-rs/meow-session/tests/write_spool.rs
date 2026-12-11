//! 代写槽（`SessionWriteSpool`）：其它线程投递的排队条目，由持有 [`SessionStore`] 的写者线程
//! 在自己的下一个写入点之前落盘。
//!
//! 会话文件只有一个写者，而 `queued_prompt` 恰恰要在回合运行中途（存储被会话线程独占时）
//! 追加。HTTP 线程只能把条目放进槽里；这里钉的是写者什么时候取、按什么顺序写、会不会重复。

use std::path::PathBuf;

use meow_session::json::{JsObject, JsValue};
use meow_session::{CreateOptions, SessionStore, SessionWriteSpool, SpooledWrite};

fn temp_store(name: &str) -> (PathBuf, SessionStore) {
    let dir = std::env::temp_dir().join(format!("meow-write-spool-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let path = dir.join("session.jsonl");
    let store = SessionStore::create(
        &path,
        dir.to_str().expect("temp dir is UTF-8"),
        &CreateOptions::default(),
    )
    .expect("create session");
    (dir, store)
}

/// 条目的 `type` 序列（内存里看到的）。
fn kinds(store: &SessionStore) -> Vec<String> {
    store
        .entries()
        .iter()
        .map(|entry| {
            entry
                .get("type")
                .and_then(JsValue::as_string)
                .map(|value| value.to_string_lossy())
                .unwrap_or_default()
        })
        .collect()
}

fn field(entry: &JsValue, key: &str) -> String {
    entry
        .get(key)
        .and_then(JsValue::as_string)
        .map(|value| value.to_string_lossy())
        .unwrap_or_default()
}

fn user_message(text: &str) -> JsValue {
    let mut message = JsObject::new();
    message.set("role", JsValue::from("user"));
    message.set("content", JsValue::from(text));
    JsValue::Object(message)
}

#[test]
fn spooled_writes_land_before_the_next_append_in_delivery_order() {
    let (dir, mut store) = temp_store("order");
    let spool = SessionWriteSpool::default();
    store.set_write_spool(spool.clone());
    // 模拟 HTTP 线程在回合运行中的三次投递：入队 a → 移除 a → 入队 b
    spool.push(SpooledWrite::QueuedPrompt {
        queue_id: "a".to_owned(),
        text: "first".to_owned(),
    });
    spool.push(SpooledWrite::QueuedPromptRemoved {
        queue_id: "a".to_owned(),
        reason: "user".to_owned(),
    });
    spool.push(SpooledWrite::QueuedPrompt {
        queue_id: "b".to_owned(),
        text: "second".to_owned(),
    });
    // 会话线程此时还没有任何写入：条目仍在槽里，没进会话
    assert_eq!(kinds(&store), ["session"]);

    store
        .append_message(&user_message("hi"))
        .expect("append message");
    assert_eq!(
        kinds(&store),
        [
            "session",
            "queued_prompt",
            "queued_prompt_removed",
            "queued_prompt",
            "message"
        ],
        "spooled entries are written first, in delivery order, before the triggering append"
    );
    let queued = store.entries()[3].clone();
    assert_eq!(field(&queued, "queueId"), "b");
    assert_eq!(field(&queued, "text"), "second");
    let removed = store.entries()[2].clone();
    assert_eq!(field(&removed, "queueId"), "a");
    assert_eq!(field(&removed, "reason"), "user");

    // 条目 id / parentId / 时间戳由写者的 env 分配：代写条目接在条目链上。
    // 第一条非头部条目的 `parentId` 是 `null`（还没有前任，与 Node 一致），所以从第二对比起。
    assert_eq!(store.entries()[1].get("parentId"), Some(&JsValue::Null));
    for pair in store.entries().windows(2).skip(1) {
        assert_eq!(
            field(&pair[1], "parentId"),
            field(&pair[0], "id"),
            "each entry's parentId is the previous entry's id"
        );
    }

    // 槽已排空：后续写入不会重复
    store
        .append_message(&user_message("again"))
        .expect("append message");
    assert_eq!(kinds(&store).len(), 6);

    // 磁盘与内存一致
    let on_disk: Vec<String> = std::fs::read_to_string(store.file_path())
        .expect("session file")
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .map(|entry| entry["type"].as_str().unwrap_or_default().to_owned())
        .collect();
    assert_eq!(on_disk, kinds(&store));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn write_partial_drains_the_spool_without_a_session_append() {
    let (dir, mut store) = temp_store("partial");
    let spool = SessionWriteSpool::default();
    store.set_write_spool(spool.clone());
    spool.push(SpooledWrite::QueuedPrompt {
        queue_id: "q".to_owned(),
        text: "queued while streaming".to_owned(),
    });
    // 流式输出期间最频繁的落盘点：partial 检查点。它也要先把槽排空。
    let input = JsValue::parse(r#"{"turnId":"t1","round":1,"content":"streaming"}"#).expect("json");
    store.write_partial(&input).expect("write partial");
    assert_eq!(kinds(&store), ["session", "queued_prompt"]);
    assert_eq!(field(&store.entries()[1], "text"), "queued while streaming");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn without_a_spool_the_write_path_is_unchanged() {
    let (dir, mut store) = temp_store("no-spool");
    store
        .append_message(&user_message("hi"))
        .expect("append message");
    store.drain_write_spool();
    assert_eq!(kinds(&store), ["session", "message"]);
    let _ = std::fs::remove_dir_all(&dir);
}
