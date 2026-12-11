//! 线上层契约：与 `scripts/rust-events-wire-contract.mjs` 录下的
//! `fixtures/events-wire/expected.json` 逐字节比对。
//!
//! 与 `tests/contract.rs` 的分工：那边验的是「44 个声明变体 × 字段矩阵」，
//! 这边只钉**线上层**——四个错序事件的 emit 字面量键序、广播层追加的
//! `traceId` / `side` / `seq`，以及联合之外的 `plugins_changed` / `workspace_changed`。
//!
//! fixture 是源码转写：样本按 emit 点（`runtime.ts` / `server.ts` 的行号记录在
//! `source` 里）逐字抄出，`JSON.stringify` 原文写盘。任何「按 types.ts 把字段捋顺」
//! 的改动都会让这里红。

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use meow_events::{
    AgentEventMeta, ApprovalKind, ApprovalRequired, CommandRisk, CommandRiskCategory,
    CommandRiskLevel, EventPayload, JsNumber, JsValue, MeowEvent, SandboxEscape, ToolCallProgress,
    TurnComplete, TurnFileChangeStat, TurnStatus, TurnUsageTotals, Usage, UsageSource,
    WireApprovalRequired, WireConversionError, WireEvent, WirePayload, WirePluginsChanged,
    WireToolCallProgress, WireTurnComplete, WireUsage, WireWorkspaceChanged,
};
use serde::Deserialize;
use serde_json::json;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Fixture {
    source: Source,
    /// `types.ts` 的声明顺序（录制脚本从联合块解析）。
    declared: BTreeMap<String, Vec<String>>,
    /// 每个 emit 点的真实键序。
    wire_order: BTreeMap<String, BTreeMap<String, WireSite>>,
    cases: Vec<Case>,
}

#[derive(Debug, Deserialize)]
struct Source {
    union: String,
    emit: BTreeMap<String, Vec<String>>,
    broadcast: BTreeMap<String, String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireSite {
    /// `文件:行号` 形式的 emit 来源。
    at: String,
    keys: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Case {
    name: String,
    #[serde(rename = "type")]
    tag: String,
    /// 本用例转写自哪个 emit 点。
    emit: String,
    /// 是否经过 runtime 的 `onEvent`（决定广播帧里有没有 `traceId` / `side`）。
    runtime: bool,
    seq: u64,
    trace_id: Option<String>,
    /// 事件本体：emit 点对象字面量的 `JSON.stringify` 原文。
    json: String,
    json_with_seq: String,
    #[serde(default)]
    json_with_frame: Option<String>,
    #[serde(default)]
    json_with_side: Option<String>,
}

fn fixture_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("fixtures")
        .join("events-wire")
        .join("expected.json")
}

fn load_fixture() -> Fixture {
    let text = std::fs::read_to_string(fixture_path())
        .unwrap_or_else(|error| panic!("读不到 events-wire fixture（先跑录制脚本）：{error}"));
    serde_json::from_str(&text).expect("events-wire fixture 不是合法 JSON")
}

/// 报出首个差异位置与上下文，方便直接定位是键序、条件字段还是数字写法出了偏差。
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

fn position(keys: &[String], key: &str) -> usize {
    keys.iter()
        .position(|candidate| candidate == key)
        .unwrap_or_else(|| panic!("键序表里没有 {key}: {keys:?}"))
}

fn parse_case(case: &Case) -> WireEvent {
    WireEvent::from_json_str(&case.json)
        .unwrap_or_else(|error| panic!("用例 {} 的反序列化失败：{error}", case.name))
}

/// 事件本体：读成 [`WireEvent`] 再写回去，必须与 emit 点的原文逐字节相等。
#[test]
fn 线上事件本体与_emit_点逐字节一致() {
    let fixture = load_fixture();
    let mut failures = Vec::new();
    for case in &fixture.cases {
        let event = parse_case(case);
        assert_eq!(
            event.tag(),
            case.tag,
            "用例 {} 的 type 与 fixture 不一致",
            case.name
        );
        let actual = event.to_json_string();
        if actual != case.json {
            failures.push(format!(
                "用例 {}（emit: {}）\n{}",
                case.name,
                case.emit,
                describe_difference(&case.json, &actual)
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "{} / {} 条线上事件与 emit 点不一致：\n\n{}",
        failures.len(),
        fixture.cases.len(),
        failures.join("\n\n")
    );
}

/// `JSON.stringify({ ...event, seq })`：seq 追加在末尾，数字按 JS 写法。
#[test]
fn 加seq后与广播口径逐字节一致() {
    let fixture = load_fixture();
    let mut failures = Vec::new();
    for case in &fixture.cases {
        let event = parse_case(case);
        let actual = event.to_json_string_with_seq(case.seq);
        if actual != case.json_with_seq {
            failures.push(format!(
                "用例 {}（seq={}）\n{}",
                case.name,
                case.seq,
                describe_difference(&case.json_with_seq, &actual)
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "{} / {} 条用例的 seq 形状与广播层不一致：\n\n{}",
        failures.len(),
        fixture.cases.len(),
        failures.join("\n\n")
    );
}

/// 广播帧：`{ ...event, traceId, seq }`（`server.ts:938` → `:887`）。
#[test]
fn 带trace_id的广播帧逐字节一致() {
    let fixture = load_fixture();
    let mut failures = Vec::new();
    let mut total = 0usize;
    for case in fixture.cases.iter().filter(|case| case.runtime) {
        total += 1;
        let event = parse_case(case);
        let actual = event.to_json_string_with_frame(case.trace_id.as_deref(), case.seq);
        let expected = case
            .json_with_frame
            .as_deref()
            .unwrap_or_else(|| panic!("用例 {} 缺少 jsonWithFrame", case.name));
        if actual != expected {
            failures.push(format!(
                "用例 {}\n{}",
                case.name,
                describe_difference(expected, &actual)
            ));
        }
    }
    assert!(total > 0, "fixture 里没有任何经过 runtime 的事件");
    assert!(
        failures.is_empty(),
        "{} / {total} 条广播帧不一致：\n\n{}",
        failures.len(),
        failures.join("\n\n")
    );
}

/// 侧边会话帧：`{ ...event, side: true, traceId, seq }`（`server.ts:1214`），
/// `side` 在 `traceId` 之前。
#[test]
fn side会话帧逐字节一致() {
    let fixture = load_fixture();
    let mut failures = Vec::new();
    let mut total = 0usize;
    for case in fixture.cases.iter().filter(|case| case.runtime) {
        total += 1;
        let event = parse_case(case);
        let actual = event.to_json_string_with_side_frame(case.trace_id.as_deref(), case.seq);
        let expected = case
            .json_with_side
            .as_deref()
            .unwrap_or_else(|| panic!("用例 {} 缺少 jsonWithSide", case.name));
        if actual != expected {
            failures.push(format!(
                "用例 {}\n{}",
                case.name,
                describe_difference(expected, &actual)
            ));
        }
    }
    assert!(total > 0, "fixture 里没有任何经过 runtime 的事件");
    assert!(
        failures.is_empty(),
        "{} / {total} 条 side 帧不一致：\n\n{}",
        failures.len(),
        failures.join("\n\n")
    );
}

/// 联合外的两个事件由 `broadcast` 直接发出，不经过 runtime 的 `onEvent`：
/// 只有 `seq`，没有 `traceId` / `side`。
#[test]
fn 联合外事件只有seq没有trace_id() {
    let fixture = load_fixture();
    let mut tags = BTreeSet::new();
    let mut total = 0usize;
    for case in fixture.cases.iter().filter(|case| !case.runtime) {
        total += 1;
        tags.insert(case.tag.as_str());
        assert!(
            case.json_with_frame.is_none() && case.json_with_side.is_none(),
            "用例 {} 不该有广播帧",
            case.name
        );
        assert!(
            !case.json.contains("traceId") && !case.json.contains("\"side\""),
            "用例 {} 的本体不该带广播字段：{}",
            case.name,
            case.json
        );
        let event = parse_case(case);
        assert!(
            event.payload.is_broadcast_only(),
            "用例 {} 应被识别为联合外事件",
            case.name
        );
        assert_eq!(event.to_json_string(), case.json);
    }
    assert_eq!(
        tags,
        BTreeSet::from(["plugins_changed", "workspace_changed"]),
        "联合外事件的覆盖不完整"
    );
    assert!(total >= 4, "联合外事件用例太少：{total}");
}

/// 用例规模与形状覆盖：四个错序事件都要有最小 / 全字段 / 带 meta / 带 traceId。
#[test]
fn 四个错序事件覆盖齐全且用例数达标() {
    let fixture = load_fixture();
    assert!(
        fixture.cases.len() >= 40,
        "用例数 {} 低于 40 的目标",
        fixture.cases.len()
    );

    for tag in [
        "approval_required",
        "usage",
        "turn_complete",
        "tool_call_progress",
    ] {
        let names: Vec<&str> = fixture
            .cases
            .iter()
            .filter(|case| case.tag == tag)
            .map(|case| case.name.as_str())
            .collect();
        assert!(
            names.iter().any(|name| name.contains("minimal")),
            "{tag} 缺少最小形态用例：{names:?}"
        );
        assert!(
            names.iter().any(|name| name.contains("full")),
            "{tag} 缺少全字段用例：{names:?}"
        );
        assert!(
            names.iter().any(|name| name.contains("meta")),
            "{tag} 缺少带 meta 的用例：{names:?}"
        );
        assert!(
            names.iter().any(|name| name.contains("traceId-null")),
            "{tag} 缺少 traceId 为 null 的广播帧用例：{names:?}"
        );
    }

    // 每个类型的用例都必须能在 `source.emit` 里找到来源行
    for case in &fixture.cases {
        let sites = fixture
            .source
            .emit
            .get(&case.tag)
            .unwrap_or_else(|| panic!("source.emit 里没有 {}", case.tag));
        assert!(
            sites.iter().any(|site| site == &case.emit),
            "用例 {} 的来源 {} 不在 source.emit[{:?}] 里",
            case.name,
            case.emit,
            case.tag
        );
    }
    assert_eq!(fixture.source.union, "src/agent/types.ts");
    for key in ["meta", "seq", "traceId", "side"] {
        let at = fixture
            .source
            .broadcast
            .get(key)
            .unwrap_or_else(|| panic!("source.broadcast 缺少 {key}"));
        assert!(at.contains("src/"), "广播来源 {key} 不是文件行号：{at}");
    }
}

/// 声明序 vs 线上序：四个事件的位置差异必须真实存在，而不是「碰巧一样」。
#[test]
fn 声明序与线上序的差异被钉住() {
    let fixture = load_fixture();

    // approval_required：声明 sessionId 在 callId 前；线上每个 emit 点都反过来，
    // 且工具审批多一个联合里没有的 workspace。
    let declared = &fixture.declared["approval_required"];
    assert!(
        position(declared, "sessionId") < position(declared, "callId"),
        "types.ts 里 sessionId 应在 callId 前"
    );
    for (variant, site) in &fixture.wire_order["approval_required"] {
        assert!(
            position(&site.keys, "callId") < position(&site.keys, "sessionId"),
            "approval_required/{variant}（{}）的 callId 应在 sessionId 前",
            site.at
        );
    }
    assert!(
        fixture.wire_order["approval_required"]["tool"]
            .keys
            .contains(&"workspace".to_owned())
    );
    assert!(!declared.contains(&"workspace".to_owned()));

    // usage：声明 model 在 source 前；最终真值帧里相反。
    let declared = &fixture.declared["usage"];
    assert!(
        position(declared, "model") < position(declared, "source"),
        "types.ts 里 model 应在 source 前"
    );
    let final_site = &fixture.wire_order["usage"]["final"];
    assert!(
        position(&final_site.keys, "source") < position(&final_site.keys, "model"),
        "usage/final（{}）的 source 应在 model 前",
        final_site.at
    );

    // turn_complete：声明 files 在 durationMs 前；线上相反。
    let declared = &fixture.declared["turn_complete"];
    assert!(
        position(declared, "files") < position(declared, "durationMs"),
        "types.ts 里 files 应在 durationMs 前"
    );
    let site = &fixture.wire_order["turn_complete"]["default"];
    assert!(
        position(&site.keys, "durationMs") < position(&site.keys, "files"),
        "turn_complete（{}）的 durationMs 应在 files 前",
        site.at
    );

    // tool_call_progress：声明 chars 在 path 前；线上相反。
    let declared = &fixture.declared["tool_call_progress"];
    assert!(
        position(declared, "chars") < position(declared, "path"),
        "types.ts 里 chars 应在 path 前"
    );
    let site = &fixture.wire_order["tool_call_progress"]["default"];
    assert!(
        position(&site.keys, "path") < position(&site.keys, "chars"),
        "tool_call_progress（{}）的 chars 应在 path 后",
        site.at
    );
}

/// 构造器路径（不走反序列化）也要产出同样的线上字节：
/// 证明类型本身钉住了 emit 序，而不是「读进来再写回去」恰好自洽。
#[test]
fn 构造器直接产出的线上字节() {
    let approval = WireEvent::new(WirePayload::ApprovalRequired(WireApprovalRequired {
        call_id: "call-1".to_owned(),
        session_id: "sess-1".to_owned(),
        workspace: Some("D:/work/meow".to_owned()),
        tool: "run_command".to_owned(),
        input: JsValue::new(json!({ "command": "ls" })),
        diff: None,
        risk: Some(CommandRisk {
            level: CommandRiskLevel::High,
            categories: vec![CommandRiskCategory::RecursiveDelete],
            reasons: vec!["递归删除目录".to_owned()],
        }),
        stale: Some(true),
        kind: Some(ApprovalKind::Tool),
        command: None,
        hook_event: None,
        matcher: None,
        source: None,
        hook_reason: Some("需要人工确认".to_owned()),
        sandbox_escape: None,
    }));
    assert_eq!(
        approval.to_json_string(),
        r#"{"type":"approval_required","callId":"call-1","sessionId":"sess-1","workspace":"D:/work/meow","tool":"run_command","input":{"command":"ls"},"risk":{"level":"high","categories":["recursive_delete"],"reasons":["递归删除目录"]},"stale":true,"kind":"tool","hookReason":"需要人工确认"}"#
    );

    let usage = WireEvent::new(WirePayload::Usage(WireUsage {
        session_id: "sess-1".to_owned(),
        round_id: "round-1".to_owned(),
        r#final: None,
        retracted: None,
        source: Some(UsageSource::Chat),
        model: None,
        input_tokens: Some(JsNumber::new(1200.0)),
        uncached_input_tokens: Some(JsNumber::new(300.0)),
        output_tokens: Some(JsNumber::new(340.0)),
        cache_read_tokens: Some(JsNumber::new(800.0)),
        cache_write_tokens: Some(JsNumber::new(100.0)),
        cache_state: None,
        cache_reason: None,
    }));
    assert_eq!(
        usage.to_json_string(),
        r#"{"type":"usage","sessionId":"sess-1","roundId":"round-1","source":"chat","inputTokens":1200,"uncachedInputTokens":300,"outputTokens":340,"cacheReadTokens":800,"cacheWriteTokens":100}"#
    );

    let turn = WireEvent::new(WirePayload::TurnComplete(WireTurnComplete {
        session_id: "sess-1".to_owned(),
        status: Some(TurnStatus::Completed),
        turn_id: Some("turn-1".to_owned()),
        duration_ms: Some(JsNumber::new(12_345.0)),
        ended_at: Some("2026-12-05T10:00:00.000Z".to_owned()),
        turn_usage: Some(TurnUsageTotals {
            input_tokens: JsNumber::new(1200.0),
            output_tokens: JsNumber::new(340.0),
            cache_read_tokens: JsNumber::new(800.0),
            cache_write_tokens: JsNumber::new(100.0),
            total_tokens: JsNumber::new(1540.0),
        }),
        files: Some(vec![TurnFileChangeStat {
            path: "src/a.ts".to_owned(),
            added: JsNumber::new(10.0),
            removed: JsNumber::new(2.0),
        }]),
        checkpoint_id: Some("ck-1".to_owned()),
        can_rewind: Some(true),
    }));
    assert_eq!(
        turn.to_json_string(),
        r#"{"type":"turn_complete","sessionId":"sess-1","status":"completed","turnId":"turn-1","durationMs":12345,"endedAt":"2026-12-05T10:00:00.000Z","turnUsage":{"inputTokens":1200,"outputTokens":340,"cacheReadTokens":800,"cacheWriteTokens":100,"totalTokens":1540},"files":[{"path":"src/a.ts","added":10,"removed":2}],"checkpointId":"ck-1","canRewind":true}"#
    );

    let progress = WireEvent::new(WirePayload::ToolCallProgress(WireToolCallProgress {
        session_id: "sess-1".to_owned(),
        count: JsNumber::new(2.0),
        tool: Some("write_file".to_owned()),
        names: Some(vec!["write_file".to_owned()]),
        path: Some("src/a.ts".to_owned()),
        chars: JsNumber::new(64.0),
    }));
    assert_eq!(
        progress.to_json_string(),
        r#"{"type":"tool_call_progress","sessionId":"sess-1","count":2,"tool":"write_file","names":["write_file"],"path":"src/a.ts","chars":64}"#
    );

    let plugins = WireEvent::new(WirePayload::PluginsChanged(WirePluginsChanged::default()));
    assert_eq!(plugins.to_json_string(), r#"{"type":"plugins_changed"}"#);
    assert_eq!(
        plugins.to_json_string_with_seq(1),
        r#"{"type":"plugins_changed","seq":1}"#
    );

    let workspace = WireEvent::new(WirePayload::WorkspaceChanged(WireWorkspaceChanged {
        session_id: Some("sess-1".to_owned()),
        root: "D:/work/meow".to_owned(),
        paths: vec!["src/a.ts".to_owned()],
        degraded: Some(true),
    }));
    assert_eq!(
        workspace.to_json_string(),
        r#"{"type":"workspace_changed","sessionId":"sess-1","root":"D:/work/meow","paths":["src/a.ts"],"degraded":true}"#
    );
}

/// 线上层与声明层可以互转，且互转不改变线上字节：
/// 这正是把两套字段顺序绑在一起的粘合剂（审批的 meta 字段还要搬回末尾）。
#[test]
fn wire与声明变体互转不改变字节() {
    let fixture = load_fixture();
    for case in fixture.cases.iter().filter(|case| case.runtime) {
        let wire = parse_case(case);
        let declared = MeowEvent::try_from(wire.clone())
            .unwrap_or_else(|error| panic!("用例 {} 转声明变体失败：{error}", case.name));
        assert_eq!(
            declared.to_json_string(),
            case.json,
            "用例 {} 的声明变体与线上字节不一致\n{}",
            case.name,
            describe_difference(&case.json, &declared.to_json_string())
        );
        // 声明层的帧包装只接受 `&str`，表达不了 `traceId: null`；那种帧由线上层负责
        if let Some(trace_id) = case.trace_id.as_deref() {
            assert_eq!(
                declared.to_json_string_with_frame(trace_id, case.seq),
                case.json_with_frame.clone().unwrap(),
                "用例 {} 的声明变体广播帧与线上不一致",
                case.name
            );
        }

        let back = WireEvent::try_from(declared)
            .unwrap_or_else(|error| panic!("用例 {} 转回线上变体失败：{error}", case.name));
        assert_eq!(
            back.to_json_string(),
            case.json,
            "用例 {} 往返后字节漂移",
            case.name
        );
    }

    // 联合外事件没有声明变体：互转必须明确报错，而不是悄悄吞掉
    for case in fixture.cases.iter().filter(|case| !case.runtime) {
        let wire = parse_case(case);
        let error = MeowEvent::try_from(wire).expect_err("联合外事件不该有声明变体");
        assert!(matches!(
            error,
            WireConversionError::NoDeclaredVariant { .. }
        ));
    }

    // 反向：联合里尚未建模线上形状的变体，转线上也必须报错
    let plain = MeowEvent::new(EventPayload::SessionTitle(meow_events::SessionTitle {
        session_id: "s".to_owned(),
        title: "t".to_owned(),
    }));
    let error = WireEvent::try_from(plain).expect_err("未建模的变体不该能转线上");
    assert!(matches!(
        error,
        WireConversionError::NoWireShape {
            tag: "session_title"
        }
    ));
}

/// 线上层的解包只认这 6 个 `type`；非法输入必须报错，不猜。
#[test]
fn 未知_type_与缺失_type_报错() {
    let unknown = WireEvent::from_json_str(r#"{"type":"tool_started","sessionId":"s"}"#)
        .expect_err("未知 type 必须报错");
    assert!(
        unknown.to_string().contains("未知的线上事件 type"),
        "{unknown}"
    );

    let missing = WireEvent::from_json_str(r#"{"callId":"c"}"#).expect_err("缺 type 必须报错");
    assert!(missing.to_string().contains("缺少 type"), "{missing}");

    assert_eq!(
        WirePayload::TAGS.to_vec(),
        vec![
            "approval_required",
            "usage",
            "turn_complete",
            "tool_call_progress",
            "plugins_changed",
            "workspace_changed",
        ]
    );
}

/// `approval_required` 的声明结构体把 meta 三键建成了普通字段：
/// 转线上时必须搬回 `AgentEventMeta`，否则线上会多出三个不该在 emit 字面量里的键。
#[test]
fn 审批的来源字段会搬回_meta() {
    let declared = MeowEvent::with_meta(
        EventPayload::ApprovalRequired(ApprovalRequired {
            call_id: "call-1".to_owned(),
            session_id: "sess-1".to_owned(),
            workspace: Some("D:/work/meow".to_owned()),
            parent_session_id: Some("parent-1".to_owned()),
            agent_id: Some("agent-1".to_owned()),
            agent_description: Some("探索源码".to_owned()),
            tool: "run_command".to_owned(),
            input: JsValue::new(json!({ "command": "ls" })),
            diff: None,
            risk: None,
            stale: None,
            kind: None,
            command: None,
            hook_event: None,
            matcher: None,
            source: None,
            hook_reason: None,
            sandbox_escape: None,
        }),
        AgentEventMeta::default(),
    );
    let wire = WireEvent::try_from(declared).expect("审批可以转线上");
    assert_eq!(
        wire.to_json_string(),
        r#"{"type":"approval_required","callId":"call-1","sessionId":"sess-1","workspace":"D:/work/meow","tool":"run_command","input":{"command":"ls"},"agentId":"agent-1","parentSessionId":"parent-1","agentDescription":"探索源码"}"#
    );
}

/// 转换器字段映射是否完整：逐字段核对一遍声明变体 ↔ 线上变体。
#[test]
fn 转换器逐字段映射() {
    let declared = Usage {
        session_id: "s".to_owned(),
        round_id: "r".to_owned(),
        r#final: Some(true),
        retracted: Some(false),
        source: Some(UsageSource::Title),
        model: Some("m".to_owned()),
        input_tokens: Some(JsNumber::new(1.0)),
        uncached_input_tokens: Some(JsNumber::new(2.0)),
        output_tokens: Some(JsNumber::new(3.0)),
        cache_read_tokens: Some(JsNumber::new(4.0)),
        cache_write_tokens: Some(JsNumber::new(5.0)),
        cache_state: Some(meow_events::CacheState::Warm),
        cache_reason: Some("命中".to_owned()),
    };
    let wire = WireUsage::from(declared.clone());
    assert_eq!(Usage::from(wire), declared);

    let turn = TurnComplete {
        session_id: "s".to_owned(),
        status: Some(TurnStatus::Aborted),
        turn_id: Some("t".to_owned()),
        duration_ms: Some(JsNumber::new(1.0)),
        ended_at: Some("e".to_owned()),
        turn_usage: None,
        files: Some(vec![TurnFileChangeStat {
            path: "p".to_owned(),
            added: JsNumber::new(1.0),
            removed: JsNumber::new(0.0),
        }]),
        checkpoint_id: Some("ck".to_owned()),
        can_rewind: Some(false),
    };
    let wire = WireTurnComplete::from(turn.clone());
    assert_eq!(TurnComplete::from(wire), turn);

    let progress = ToolCallProgress {
        session_id: "s".to_owned(),
        count: JsNumber::new(1.0),
        tool: Some("t".to_owned()),
        names: None,
        path: Some("p".to_owned()),
        chars: Some(JsNumber::new(9.0)),
    };
    let wire = WireToolCallProgress::from(progress.clone());
    assert_eq!(ToolCallProgress::from(wire), progress);

    let details = ApprovalRequired {
        call_id: "c".to_owned(),
        session_id: "s".to_owned(),
        workspace: None,
        parent_session_id: None,
        agent_id: None,
        agent_description: None,
        tool: "t".to_owned(),
        input: JsValue::new(json!({})),
        diff: None,
        risk: None,
        stale: None,
        kind: Some(ApprovalKind::Hook),
        command: Some("cmd".to_owned()),
        hook_event: Some("PreToolUse".to_owned()),
        matcher: None,
        source: None,
        hook_reason: None,
        sandbox_escape: Some(SandboxEscape {
            command: "cmd".to_owned(),
            detail: "denied".to_owned(),
        }),
    };
    let wire = WireApprovalRequired::from(details.clone());
    assert_eq!(ApprovalRequired::from(wire), details);
}
