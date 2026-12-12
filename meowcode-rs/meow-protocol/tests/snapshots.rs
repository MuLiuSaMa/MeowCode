//! 生成 TS 绑定与 JSON Schema，并与仓库内的快照比对。
//!
//! 快照只在类型确实要变的时候才更新：`UPDATE_SNAPSHOTS=1 cargo test -p meow-protocol`。
//! 平时（CI / `cargo test`）只比对，不改文件——改了线上类型而忘了同步，这里会红。

use std::path::PathBuf;
use std::{fs, path::Path};

use meow_protocol::*;
use schemars::JsonSchema;
use ts_rs::TS;

fn crate_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// git 可能把行尾换成 CRLF：两边都按 LF 比较。
fn normalize(text: &str) -> String {
    text.replace("\r\n", "\n")
}

fn write_or_compare(path: &Path, content: &str) {
    if std::env::var_os("UPDATE_SNAPSHOTS").is_some() {
        fs::write(path, content).unwrap();
        return;
    }
    let existing = fs::read_to_string(path).unwrap_or_else(|error| {
        panic!(
            "{} 缺失（{error}）：先跑 UPDATE_SNAPSHOTS=1 cargo test -p meow-protocol",
            path.display()
        )
    });
    assert_eq!(
        normalize(&existing),
        normalize(content),
        "{} 与按当前类型生成的结果不一致；确认是有意的改动后用 UPDATE_SNAPSHOTS=1 更新",
        path.display()
    );
}

fn check_type<T: TS + JsonSchema + 'static>() {
    // 导出到临时目录再比对：直接导出到仓库会变成「每次跑测试都悄悄更新快照」
    let staging =
        std::env::temp_dir().join(format!("meow-protocol-bindings-{}", std::process::id()));
    let _ = fs::remove_dir_all(&staging);
    fs::create_dir_all(&staging).unwrap();
    <T as TS>::export_all_to(&staging).unwrap();

    let bindings = crate_dir().join("bindings");
    fs::create_dir_all(&bindings).unwrap();
    for entry in fs::read_dir(&staging).unwrap() {
        let entry = entry.unwrap();
        let generated = fs::read_to_string(entry.path()).unwrap();
        write_or_compare(&bindings.join(entry.file_name()), &generated);
    }
    let _ = fs::remove_dir_all(&staging);

    let schema_dir = crate_dir().join("schema");
    fs::create_dir_all(&schema_dir).unwrap();
    // `gen` 在 2024 edition 里是关键字
    let schema = schemars::r#gen::SchemaGenerator::default().into_root_schema_for::<T>();
    let schema = serde_json::to_string_pretty(&schema).unwrap() + "\n";
    let name = <T as TS>::ident();
    write_or_compare(&schema_dir.join(format!("{name}.json")), &schema);
}

#[test]
fn bindings_and_schemas_match_snapshots() {
    macro_rules! check {
        ($($ty:ty),* $(,)?) => {
            $(check_type::<$ty>();)*
        };
    }
    check!(
        SessionWorktree,
        SessionSummary,
        SessionsResponse,
        SearchRole,
        OffsetRange,
        SearchSnippet,
        SearchContextMessage,
        SessionSearchHit,
        SearchResult,
        MemoryItem,
        MemoryListResponse,
        MemoryClearResponse,
        MemoryFileResponse,
        MemoryWriteResponse,
        RuleSummary,
        RuleRecord,
        RulesResponse,
        HarnessArchitectureSummary,
        HarnessListResponse,
        HarnessDeleteResponse,
        TokenUsage,
        ToolCall,
        ToolCallFunction,
        AssistantMessage,
        StreamOutcome,
        HealthResponse,
        ErrorBody,
        ErrorDetail,
    );
}

#[test]
fn server_messages_use_the_wire_shape_main_cjs_expects() {
    let ready = serde_json::to_string(&ServerMessage::Ready {
        url: "http://127.0.0.1:41234".to_owned(),
        version: "1.7.0".to_owned(),
    })
    .unwrap();
    assert_eq!(
        ready,
        r#"{"type":"ready","url":"http://127.0.0.1:41234","version":"1.7.0"}"#
    );
    let perf: ServerMessage =
        serde_json::from_str(r#"{"type":"perf","rssMB":12.5,"privateMB":9,"cpu":1.5}"#).unwrap();
    assert_eq!(
        perf,
        ServerMessage::Perf {
            rss_mb: 12.5,
            private_mb: 9.0,
            cpu: 1.5
        }
    );
    assert_eq!(
        serde_json::from_str::<ControlMessage>(r#"{"type":"shutdown"}"#).unwrap(),
        ControlMessage::Shutdown
    );
    assert_eq!(
        serde_json::from_str::<ControlMessage>(r#"{"type":"perf"}"#).unwrap(),
        ControlMessage::Perf
    );
}

#[test]
fn optional_fields_are_omitted_not_nulled() {
    let bare = SessionSummary {
        id: "s1".to_owned(),
        cwd: "D:/w".to_owned(),
        created_at: "2026-11-01T00:00:00.000Z".to_owned(),
        updated_at: "2026-11-01T00:00:00.000Z".to_owned(),
        title: None,
        message_count: 0,
        worktree: None,
        file_path: "D:/s/s1.jsonl".to_owned(),
    };
    // serde_json::to_value 会给 map 排序，看不到输出顺序：键序要看序列化字符串
    let text = serde_json::to_string(&bare).unwrap();
    assert_eq!(
        text,
        r#"{"id":"s1","cwd":"D:/w","createdAt":"2026-11-01T00:00:00.000Z","updatedAt":"2026-11-01T00:00:00.000Z","title":null,"messageCount":0,"filePath":"D:/s/s1.jsonl"}"#
    );
}
