//! 流式增量契约（`fixtures/stream/`）：Node 三个协议的真实 streamer 回调序列 → Rust 逐字节对齐。
//!
//! 比什么（全部逐字节）：
//! - **chunk 序列**：每条归一后的 `StreamChunk` 序列化原文（键序、可选字段、数字写法）；
//! - **最终结果**：`StreamOutcome` 序列化原文，或服务商错误 / 不完整流的错误分类与文案。
//!
//! 分块是 Node 录制时的真实网络边界（含把多字节字符切开的用例），Rust 侧用桩字节流回放，
//! 不发网络。录制：`node scripts/rust-stream-contract.mjs record`（用例表 `write`）。

use std::path::{Path, PathBuf};

use base64::Engine;
use futures_util::stream;
use meow_core::stream::{StreamChunk, StreamOptions, read_stream};
use meow_providers::ReplayError;
use meow_providers::net::{ByteStream, NetError, Protocol, TransportError};
use serde::Deserialize;
use serde_json::Value;

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../fixtures/stream");

#[derive(Deserialize)]
struct CaseTable {
    cases: Vec<Case>,
}

#[derive(Deserialize)]
struct Case {
    name: String,
    /// 缺省是 `openai-chat-completions`
    #[serde(default)]
    protocol: Option<String>,
    /// `openai-responses` 的增量链：给了最终结果才回传 `responseId`
    #[serde(default)]
    incremental: bool,
    /// base64 分块（网络边界）
    chunks: Vec<String>,
}

#[derive(Deserialize)]
struct Recording {
    /// `JSON.stringify(chunk)` 原文
    chunks: Vec<String>,
    #[serde(default)]
    outcome: Option<Value>,
    /// `"provider"` 或 `"incomplete"`
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    message: Option<String>,
}

fn fixtures_dir() -> PathBuf {
    Path::new(FIXTURES).to_path_buf()
}

fn load_table() -> CaseTable {
    let text = std::fs::read_to_string(fixtures_dir().join("cases.json")).expect(
        "meowcode-rs/fixtures/stream/cases.json is missing: run `node scripts/rust-stream-contract.mjs write`",
    );
    serde_json::from_str(&text).expect("cases.json must parse")
}

fn load_recording(name: &str) -> Recording {
    let path = fixtures_dir().join("node").join(format!("{name}.json"));
    let text = std::fs::read_to_string(&path).unwrap_or_else(|error| {
        panic!(
            "{} is missing ({error}): run `node scripts/rust-stream-contract.mjs record`",
            path.display()
        )
    });
    serde_json::from_str(&text).expect("recording must parse")
}

fn byte_stream(chunks: Vec<Vec<u8>>) -> ByteStream {
    Box::pin(stream::iter(
        chunks.into_iter().map(Ok::<Vec<u8>, TransportError>),
    ))
}

#[tokio::test]
async fn chunks_and_outcomes_match_the_node_streamers() {
    let table = load_table();
    assert!(table.cases.len() >= 15, "the case table looks truncated");
    let protocols: Vec<Protocol> = table
        .cases
        .iter()
        .map(|case| Protocol::parse(case.protocol.as_deref()))
        .collect();
    for protocol in [
        Protocol::ChatCompletions,
        Protocol::AnthropicMessages,
        Protocol::OpenAiResponses,
    ] {
        assert!(
            protocols.contains(&protocol),
            "fixtures must cover {}",
            protocol.as_str()
        );
    }

    let mut failures = Vec::new();
    for case in &table.cases {
        let recording = load_recording(&case.name);
        let chunks: Vec<Vec<u8>> = case
            .chunks
            .iter()
            .map(|chunk| {
                base64::engine::general_purpose::STANDARD
                    .decode(chunk)
                    .expect("chunk must be base64")
            })
            .collect();

        let clock = || 0.0f64;
        let mut options = StreamOptions::new(Protocol::parse(case.protocol.as_deref()), &clock);
        options.incremental_active = case.incremental;

        let mut chunks_out: Vec<StreamChunk> = Vec::new();
        let result = read_stream(byte_stream(chunks), &options, &mut |chunk| {
            chunks_out.push(chunk)
        })
        .await;

        let actual: Vec<String> = chunks_out
            .iter()
            .map(|chunk| serde_json::to_string(&chunk.to_json()).expect("chunk serializes"))
            .collect();
        if actual != recording.chunks {
            failures.push(format!(
                "{}: chunks diverge\n  node: {:?}\n  rust: {:?}",
                case.name, recording.chunks, actual
            ));
            continue;
        }

        match (recording.error.as_deref(), result) {
            (None, Ok(outcome)) => {
                let expected = recording
                    .outcome
                    .as_ref()
                    .unwrap_or_else(|| panic!("{}: recording has no outcome", case.name));
                let actual = serde_json::to_string(&outcome).expect("outcome serializes");
                let expected = serde_json::to_string(expected).expect("outcome serializes");
                if actual != expected {
                    failures.push(format!(
                        "{}: outcome diverges\n  node: {expected}\n  rust: {actual}",
                        case.name
                    ));
                }
            }
            (Some("incomplete"), Err(NetError::Replay(ReplayError::Incomplete))) => {}
            (Some("provider"), Err(NetError::Replay(ReplayError::Provider(message)))) => {
                if recording.message.as_deref() != Some(message.as_str()) {
                    failures.push(format!(
                        "{}: provider error diverges\n  node: {:?}\n  rust: {:?}",
                        case.name, recording.message, message
                    ));
                }
            }
            (expected, actual) => failures.push(format!(
                "{}: error class diverges\n  node: {expected:?}\n  rust: {actual:?}",
                case.name
            )),
        }
    }

    assert!(
        failures.is_empty(),
        "stream contract failed:\n{}",
        failures.join("\n")
    );
}

#[tokio::test]
async fn transport_errors_propagate_after_emitted_chunks() {
    let body: ByteStream = Box::pin(stream::iter(vec![
        Ok::<Vec<u8>, TransportError>(
            b"data: {\"choices\":[{\"delta\":{\"content\":\"x\"}}]}\n\n".to_vec(),
        ),
        Err(TransportError::Body("boom".to_owned())),
    ]));
    let clock = || 0.0f64;
    let options = StreamOptions::new(Protocol::ChatCompletions, &clock);

    let mut chunks = Vec::new();
    let error = read_stream(body, &options, &mut |chunk| chunks.push(chunk))
        .await
        .unwrap_err();
    assert_eq!(error, NetError::Transport("boom".to_owned()));
    // 传输层失败不影响已经产出的增量
    assert_eq!(
        chunks,
        vec![StreamChunk::Text {
            delta: "x".to_owned()
        }]
    );
}
