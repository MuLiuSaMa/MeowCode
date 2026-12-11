//! 真实回合的事件契约：`fixtures/turn/node/{text,read-tool,approval}.json` 是 Node 侧
//! 跑完整回合录下的原文（事件本体、广播帧、会话文件、请求体）。
//!
//! 这里只钉「线上字节」：每条事件读成 [`MeowEvent`] 再写回去必须与原文字节相等，
//! 广播帧按 `{ ...event, traceId, seq }` 的口径重放也必须相等。
//!
//! 事件本体走的是 emit 点的字面键序，与 `types.ts` 的声明顺序并不一致
//! （usage 的 `source` 在 `model` 之前、turn_complete 的 `files` 在 `turnUsage` 之后），
//! 所以这些用例失败通常意味着有人按类型声明把字段「捋顺」了。

use std::collections::BTreeSet;
use std::path::PathBuf;

use meow_events::MeowEvent;
use serde::Deserialize;

/// fixture 覆盖的三个回合；名字同时是 `node/<name>.json` 的文件名。
const CASES: [&str; 3] = ["text", "read-tool", "approval"];

/// 三个用例合起来必须覆盖到的 type。少一个就说明录制漏了关键路径。
const REQUIRED_TYPES: [&str; 13] = [
    "message_start",
    "checkpoint_created",
    "assistant_delta",
    "usage",
    "message_complete",
    "turn_complete",
    "tool_call_progress",
    "tool_started",
    "tool_output",
    "tool_finished",
    "approval_required",
    "approval_resolved",
    "file_changed",
];

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TurnFixture {
    name: String,
    trace_id: String,
    /// 事件本体的 JSON 原文（emit 点产物，未带 traceId/seq）
    events: Vec<String>,
    /// 广播出去的帧
    frames: Vec<Frame>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Frame {
    trace_id: String,
    seq: u64,
    /// 整条帧的 JSON 原文，含 traceId 与 seq
    json: String,
}

fn fixture_path(case: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("fixtures")
        .join("turn")
        .join("node")
        .join(format!("{case}.json"))
}

fn load(case: &str) -> TurnFixture {
    let path = fixture_path(case);
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("读不到 {}（fixtures 应已录好）：{error}", path.display()));
    let fixture: TurnFixture = serde_json::from_str(&text)
        .unwrap_or_else(|error| panic!("{} 不是合法的回合 fixture：{error}", path.display()));
    assert_eq!(
        fixture.name,
        case,
        "{} 的 name 与文件名不一致",
        path.display()
    );
    fixture
}

fn load_all() -> Vec<TurnFixture> {
    CASES.iter().map(|case| load(case)).collect()
}

/// 报出首个差异位置与上下文，方便直接定位是键序、可选字段还是数字写法出了偏差。
fn describe_difference(expected: &str, actual: &str) -> String {
    let expected_bytes = expected.as_bytes();
    let actual_bytes = actual.as_bytes();
    let index = expected_bytes
        .iter()
        .zip(actual_bytes)
        .position(|(left, right)| left != right)
        .unwrap_or_else(|| expected_bytes.len().min(actual_bytes.len()));

    let window = |text: &str| {
        let bytes = text.as_bytes();
        let start = index.saturating_sub(48);
        let end = (index + 48).min(bytes.len());
        let before = String::from_utf8_lossy(&bytes[start..index.min(bytes.len())]).into_owned();
        let after = String::from_utf8_lossy(&bytes[index.min(bytes.len())..end]).into_owned();
        format!("…{before}⟦{after}…")
    };

    format!(
        "首个差异在字节 {index}（期望长度 {}，实际长度 {}）\n  期望: {}\n  实际: {}",
        expected.len(),
        actual.len(),
        window(expected),
        window(actual)
    )
}

#[test]
fn 真实回合的事件本体与_node_逐字节一致() {
    let fixtures = load_all();
    let mut failures = Vec::new();
    let mut total = 0usize;

    for fixture in &fixtures {
        for (index, text) in fixture.events.iter().enumerate() {
            total += 1;
            let event = MeowEvent::from_json_str(text).unwrap_or_else(|error| {
                panic!(
                    "{} 第 {index} 条事件反序列化失败：{error}\n  原文: {text}",
                    fixture.name
                )
            });
            let actual = event.to_json_string();
            if actual != *text {
                failures.push(format!(
                    "{} 第 {index} 条（{}）\n{}",
                    fixture.name,
                    event.tag(),
                    describe_difference(text, &actual)
                ));
            }
        }
    }

    assert!(total > 0, "fixtures 里没有任何事件");
    assert!(
        failures.is_empty(),
        "{} / {total} 条事件与 Node 不一致：\n\n{}",
        failures.len(),
        failures.join("\n\n")
    );
}

#[test]
fn 广播帧按展开口径与_node_逐字节一致() {
    let fixtures = load_all();
    let mut failures = Vec::new();
    let mut total = 0usize;

    for fixture in &fixtures {
        assert_eq!(
            fixture.frames.len(),
            fixture.events.len(),
            "{} 的帧数与事件数不一致",
            fixture.name
        );
        for (index, frame) in fixture.frames.iter().enumerate() {
            total += 1;
            assert_eq!(
                frame.trace_id, fixture.trace_id,
                "{} 第 {index} 帧的 traceId 与回合不一致",
                fixture.name
            );
            let event = MeowEvent::from_json_str(&frame.json).unwrap_or_else(|error| {
                panic!(
                    "{} 第 {index} 帧反序列化失败：{error}\n  原文: {}",
                    fixture.name, frame.json
                )
            });
            let actual = event.to_json_string_with_frame(&frame.trace_id, frame.seq);
            if actual != frame.json {
                failures.push(format!(
                    "{} 第 {index} 帧（{}，seq={}）\n{}",
                    fixture.name,
                    event.tag(),
                    frame.seq,
                    describe_difference(&frame.json, &actual)
                ));
            }
        }
    }

    assert!(total > 0, "fixtures 里没有任何帧");
    assert!(
        failures.is_empty(),
        "{} / {total} 帧与 Node 不一致：\n\n{}",
        failures.len(),
        failures.join("\n\n")
    );
}

#[test]
fn 三个用例覆盖到全部关键_type() {
    let mut covered = BTreeSet::new();
    for fixture in load_all() {
        assert!(!fixture.events.is_empty(), "{} 没有录到事件", fixture.name);
        for text in &fixture.events {
            let event = MeowEvent::from_json_str(text)
                .unwrap_or_else(|error| panic!("{} 的事件反序列化失败：{error}", fixture.name));
            covered.insert(event.tag());
        }
    }

    let missing: Vec<&str> = REQUIRED_TYPES
        .iter()
        .copied()
        .filter(|tag| !covered.contains(*tag))
        .collect();
    assert!(
        missing.is_empty(),
        "三个用例没有覆盖这些 type：{missing:?}（已覆盖：{covered:?}）"
    );
}

/// 反向守卫：usage 的 emit 键序是 `source` 在 `model` 之前（`runtime.ts` 的
/// `{ type, sessionId, roundId, final, source, model, ...usage }`），与 `types.ts`
/// 把 `model` 声明在前的顺序相反。这里把两个字段的位置对调后再读进来，
/// 若 Rust 侧能原样吐回对调后的文本，就说明有人把字段顺序改回了声明序。
#[test]
fn usage_的_source_不能与_model_对调() {
    let (original, swapped) = usage_with_source_and_model();
    assert_ne!(swapped, original, "对调没有改变原文，用例本身就没造出差异");

    let event = MeowEvent::from_json_str(&swapped)
        .expect("对调字段位置后的 usage 仍应能反序列化（键序不影响解析）");
    let emitted = event.to_json_string();
    assert_ne!(
        emitted,
        swapped,
        "usage 的 source 与 model 对调后仍能原样序列化：键序退回了 types.ts 的声明序\n{}",
        describe_difference(&swapped, &emitted)
    );
    assert_eq!(
        emitted,
        original,
        "usage 的键序应与真实 emit 一致\n{}",
        describe_difference(&original, &emitted)
    );
}

/// 找一条同时带 `source` 与 `model` 的 usage 事件，返回（原文，两者位置对调后的文本）。
fn usage_with_source_and_model() -> (String, String) {
    for fixture in load_all() {
        for text in &fixture.events {
            let value: serde_json::Value =
                serde_json::from_str(text).expect("fixture 里的原文都是合法 JSON");
            if value.get("type").and_then(|tag| tag.as_str()) != Some("usage") {
                continue;
            }
            let (Some(source), Some(model)) = (value.get("source"), value.get("model")) else {
                continue;
            };
            let source = format!("\"source\":{source}");
            let model = format!("\"model\":{model}");
            let adjacent = format!("{source},{model}");
            if text.contains(&adjacent) {
                let swapped = text.replace(&adjacent, &format!("{model},{source}"));
                return (text.clone(), swapped);
            }
        }
    }
    panic!("fixtures 里找不到同时带 source 与 model 的 usage 事件");
}
