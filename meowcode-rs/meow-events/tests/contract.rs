//! 事件协议契约：与 `scripts/rust-events-contract.mjs` 录下的 Node 侧 `JSON.stringify`
//! 原文逐字节比对。
//!
//! fixture 由录制脚本从 `src/agent/types.ts` 解析出的变体/字段清单生成，
//! 每条用例带「事件本体」与「加 seq 后」两份原文；这里把同一份 JSON 读成
//! [`MeowEvent`] 再写回去，任何键序、可选字段、数字写法的偏差都会在这里露馅。

use std::collections::BTreeSet;
use std::path::PathBuf;

use meow_events::{
    AgentEventMeta, AgentRole, ApprovalKind, CommandRisk, CommandRiskCategory, CommandRiskLevel,
    EventPayload, JsNumber, JsValue, MeowEvent, PlanStep, PlanStepStatus, StringRecord, ToolImage,
    ToolVideoRef, TurnFileChangeStat, TurnStatus, TurnUsageTotals, UsageSource, variant_manifest,
};
use serde::{Deserialize, Serialize};
use serde_json::json;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Fixture {
    manifest: Vec<ManifestEntry>,
    cases: Vec<Case>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ManifestEntry {
    #[serde(rename = "type")]
    tag: String,
    has_session_id: bool,
    session_id_required: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Case {
    name: String,
    variant: String,
    seq: u64,
    json: String,
    json_with_seq: String,
}

fn fixture_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("fixtures")
        .join("events")
        .join("expected.json")
}

fn load_fixture() -> Fixture {
    let text = std::fs::read_to_string(fixture_path())
        .unwrap_or_else(|error| panic!("读不到 events fixture（先跑录制脚本）：{error}"));
    serde_json::from_str(&text).expect("events fixture 不是合法 JSON")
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
fn 事件本体与_node_的_json_stringify_逐字节一致() {
    let fixture = load_fixture();
    let mut failures = Vec::new();
    for case in &fixture.cases {
        let event = MeowEvent::from_json_str(&case.json)
            .unwrap_or_else(|error| panic!("用例 {} 反序列化失败：{error}", case.name));
        assert_eq!(
            event.tag(),
            case.variant,
            "用例 {} 的 type 不匹配",
            case.name
        );
        let actual = event.to_json_string();
        if actual != case.json {
            failures.push(format!(
                "用例 {}\n{}",
                case.name,
                describe_difference(&case.json, &actual)
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "{} / {} 条用例与 Node 不一致：\n{}",
        failures.len(),
        fixture.cases.len(),
        failures.join("\n\n")
    );
}

#[test]
fn 加seq后与_node_的_json_stringify_逐字节一致() {
    let fixture = load_fixture();
    let mut failures = Vec::new();
    for case in &fixture.cases {
        let event = MeowEvent::from_json_str(&case.json)
            .unwrap_or_else(|error| panic!("用例 {} 反序列化失败：{error}", case.name));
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
        "{} / {} 条用例的 seq 形状与 Node 不一致：\n{}",
        failures.len(),
        fixture.cases.len(),
        failures.join("\n\n")
    );
}

#[test]
fn 变体清单与_types_ts_一致() {
    let fixture = load_fixture();
    let actual = serde_json::to_value(variant_manifest()).expect("清单可序列化");
    let expected = serde_json::to_value(&fixture.manifest).expect("清单可序列化");
    assert_eq!(
        actual, expected,
        "Rust 侧的 variant_manifest() 与 types.ts 解析结果不一致"
    );
    // 清单顺序必须与 EventPayload::TAGS 一致，否则「按 type 分发」与清单会各说各话
    let tags: Vec<&str> = variant_manifest().iter().map(|info| info.tag).collect();
    assert_eq!(tags, EventPayload::TAGS.to_vec());
}

#[test]
fn 全部变体都被用例覆盖() {
    let fixture = load_fixture();
    let covered: BTreeSet<&str> = fixture
        .cases
        .iter()
        .map(|case| case.variant.as_str())
        .collect();
    let missing: Vec<&str> = EventPayload::TAGS
        .iter()
        .copied()
        .filter(|tag| !covered.contains(tag))
        .collect();
    assert!(missing.is_empty(), "这些变体没有任何用例：{missing:?}");
    assert!(
        fixture.cases.len() >= 200,
        "用例数 {} 低于 200 的目标",
        fixture.cases.len()
    );
}

/// 构造器路径（不走反序列化）也要产出同样的线上字节：证明类型本身没写错，
/// 而不只是「读进来再写回去」恰好自洽。
#[test]
fn 构造器直接产出的字节与_node_一致() {
    let event = MeowEvent::new(EventPayload::ToolOutput(meow_events::ToolOutput {
        session_id: "sess-1".to_owned(),
        call_id: "call-1".to_owned(),
        output: "total 0".to_owned(),
        truncated: false,
        spilled: Some("artifacts/call-1.txt".to_owned()),
        images: Some(vec![ToolImage {
            data: "iVBORw0KGgo=".to_owned(),
            mime_type: "image/png".to_owned(),
        }]),
        videos: Some(vec![ToolVideoRef {
            path: "clips/demo.mp4".to_owned(),
            mime_type: "video/mp4".to_owned(),
            name: "demo.mp4".to_owned(),
            size_bytes: JsNumber::new(1_048_576.0),
        }]),
    }));
    assert_eq!(
        event.to_json_string(),
        r#"{"type":"tool_output","sessionId":"sess-1","callId":"call-1","output":"total 0","truncated":false,"spilled":"artifacts/call-1.txt","images":[{"data":"iVBORw0KGgo=","mimeType":"image/png"}],"videos":[{"path":"clips/demo.mp4","mimeType":"video/mp4","name":"demo.mp4","sizeBytes":1048576}]}"#
    );

    let turn = MeowEvent::new(EventPayload::TurnComplete(meow_events::TurnComplete {
        session_id: "sess-1".to_owned(),
        status: Some(TurnStatus::Completed),
        turn_id: Some("turn-1".to_owned()),
        files: Some(vec![TurnFileChangeStat {
            path: "src/a.ts".to_owned(),
            added: JsNumber::new(10.0),
            removed: JsNumber::new(2.0),
        }]),
        checkpoint_id: Some("ck-1".to_owned()),
        can_rewind: Some(true),
        duration_ms: Some(JsNumber::new(12_345.0)),
        ended_at: Some("2026-12-05T10:00:00.000Z".to_owned()),
        turn_usage: Some(TurnUsageTotals {
            input_tokens: JsNumber::new(1200.0),
            output_tokens: JsNumber::new(340.0),
            cache_read_tokens: JsNumber::new(800.0),
            cache_write_tokens: JsNumber::new(100.0),
            total_tokens: JsNumber::new(1540.0),
        }),
    }));
    assert_eq!(
        turn.to_json_string(),
        r#"{"type":"turn_complete","sessionId":"sess-1","status":"completed","turnId":"turn-1","durationMs":12345,"endedAt":"2026-12-05T10:00:00.000Z","turnUsage":{"inputTokens":1200,"outputTokens":340,"cacheReadTokens":800,"cacheWriteTokens":100,"totalTokens":1540},"files":[{"path":"src/a.ts","added":10,"removed":2}],"checkpointId":"ck-1","canRewind":true}"#
    );
}

/// meta 的合并口径：`{ ...event, agentId, parentSessionId, agentDescription }`。
/// 变体已声明的键原地覆盖（位置不变），未声明的键按顺序追加在末尾。
#[test]
fn meta按_js_展开语义合并() {
    let meta = AgentEventMeta {
        agent_id: Some("agent-9".to_owned()),
        parent_session_id: Some("parent-9".to_owned()),
        agent_description: Some("子 Agent 描述".to_owned()),
    };

    // 未声明任何 meta 键的变体：三个键按顺序追加在末尾
    let tool_started = MeowEvent::with_meta(
        EventPayload::ToolStarted(meow_events::ToolStarted {
            session_id: "sess-1".to_owned(),
            call_id: "call-1".to_owned(),
            tool: "run_command".to_owned(),
            input: JsValue::new(json!({ "command": "ls" })),
        }),
        meta.clone(),
    );
    assert_eq!(
        tool_started.to_json_string(),
        r#"{"type":"tool_started","sessionId":"sess-1","callId":"call-1","tool":"run_command","input":{"command":"ls"},"agentId":"agent-9","parentSessionId":"parent-9","agentDescription":"子 Agent 描述"}"#
    );

    // subagent_started 自己声明了 parentSessionId / agentId：原地覆盖，agentDescription 追加
    let subagent = MeowEvent::with_meta(
        EventPayload::SubagentStarted(meow_events::SubagentStarted {
            session_id: "sess-1".to_owned(),
            parent_session_id: "sess-1".to_owned(),
            agent_id: "agent-1".to_owned(),
            call_id: "call-5".to_owned(),
            description: "探索源码".to_owned(),
            agent_type: Some(AgentRole::Explore),
            background: Some(false),
            prompt: "读 src/agent".to_owned(),
            started_at: "2026-12-05T09:59:00.000Z".to_owned(),
        }),
        meta.clone(),
    );
    assert_eq!(
        subagent.to_json_string(),
        r#"{"type":"subagent_started","sessionId":"sess-1","parentSessionId":"parent-9","agentId":"agent-9","callId":"call-5","description":"探索源码","agentType":"explore","background":false,"prompt":"读 src/agent","startedAt":"2026-12-05T09:59:00.000Z","agentDescription":"子 Agent 描述"}"#
    );

    // workflow_gate 声明了可选的 agentId：线上两个 emit 点都会带它，meta 原地覆盖（位置在 message 之前）
    let gate = MeowEvent::with_meta(
        EventPayload::WorkflowGate(meow_events::WorkflowGate {
            session_id: "sess-1".to_owned(),
            lane_id: "lane-1".to_owned(),
            gate: "G5".to_owned(),
            verdict: meow_events::GateVerdict::Pass,
            agent_id: Some("agent-1".to_owned()),
            message: "评审通过".to_owned(),
        }),
        meta.clone(),
    );
    assert_eq!(
        gate.to_json_string(),
        r#"{"type":"workflow_gate","sessionId":"sess-1","laneId":"lane-1","gate":"G5","verdict":"pass","agentId":"agent-9","message":"评审通过","parentSessionId":"parent-9","agentDescription":"子 Agent 描述"}"#
    );

    // 变体没带 agentId（对象里根本没这个键）时，JS 展开会把 meta 的 agentId 追加到末尾，
    // 而不是补回声明位置 —— 位置由「事件对象里有没有这个键」决定，不由类型声明决定。
    let gate_without_agent = MeowEvent::with_meta(
        EventPayload::WorkflowGate(meow_events::WorkflowGate {
            session_id: "sess-1".to_owned(),
            lane_id: "lane-1".to_owned(),
            gate: "G5".to_owned(),
            verdict: meow_events::GateVerdict::Pass,
            agent_id: None,
            message: "评审通过".to_owned(),
        }),
        meta,
    );
    assert_eq!(
        gate_without_agent.to_json_string(),
        r#"{"type":"workflow_gate","sessionId":"sess-1","laneId":"lane-1","gate":"G5","verdict":"pass","message":"评审通过","agentId":"agent-9","parentSessionId":"parent-9","agentDescription":"子 Agent 描述"}"#
    );
}

/// seq 追加在末尾；`meow-server` 广播时附加的 traceId / side 不属于事件本体，读进来会被忽略。
#[test]
fn seq追加在末尾且广播附加字段被忽略() {
    let event = MeowEvent::from_json_str(
        r#"{"type":"error","sessionId":"sess-1","message":"出错了","traceId":"t-1","side":true,"seq":7}"#,
    )
    .expect("带广播附加字段的事件仍可解析");
    assert_eq!(
        event.to_json_string(),
        r#"{"type":"error","sessionId":"sess-1","message":"出错了"}"#
    );
    assert_eq!(
        event.to_json_string_with_seq(7),
        r#"{"type":"error","sessionId":"sess-1","message":"出错了","seq":7}"#
    );
}

/// 可选字段缺省时不出现（不是 null）；`job_exited.code` 是 `number | null`，恒定出现。
#[test]
fn 可选字段缺省不出现而_code_恒定出现() {
    let minimal = MeowEvent::from_json_str(
        r#"{"type":"tool_output","sessionId":"s","callId":"c","output":"o","truncated":true}"#,
    )
    .expect("最小形态可解析");
    assert_eq!(
        minimal.to_json_string(),
        r#"{"type":"tool_output","sessionId":"s","callId":"c","output":"o","truncated":true}"#
    );

    let killed = MeowEvent::from_json_str(
        r#"{"type":"job_exited","sessionId":"s","jobId":"j","command":"pnpm dev","code":null}"#,
    )
    .expect("code=null 可解析");
    assert_eq!(
        killed.to_json_string(),
        r#"{"type":"job_exited","sessionId":"s","jobId":"j","command":"pnpm dev","code":null}"#
    );
}

/// `Record<string, string>` 保持插入序（不能被字典序重排）。
#[test]
fn record_保持插入顺序() {
    let roadmap = MeowEvent::new(EventPayload::WorkflowRoadmap(
        meow_events::WorkflowRoadmap {
            session_id: "s".to_owned(),
            tier: meow_events::WorkflowTier::T1,
            completed: false,
            lanes: vec![meow_events::WorkflowRoadmapLane {
                id: "lane-1".to_owned(),
                objective: "o".to_owned(),
                status: "running".to_owned(),
                gates: StringRecord::new(vec![
                    ("G5".to_owned(), "fail".to_owned()),
                    ("G4".to_owned(), "pass".to_owned()),
                ]),
                repair_count: JsNumber::new(2.0),
            }],
        },
    ));
    assert_eq!(
        roadmap.to_json_string(),
        r#"{"type":"workflow_roadmap","sessionId":"s","tier":"T1","completed":false,"lanes":[{"id":"lane-1","objective":"o","status":"running","gates":{"G5":"fail","G4":"pass"},"repairCount":2}]}"#
    );
}

/// 载荷类型自身的键序（ToolImage / ToolVideoRef / CommandRisk / PlanStep …）照抄 TS。
#[test]
fn 载荷类型键序与_ts_一致() {
    let approval = MeowEvent::new(EventPayload::ApprovalRequired(
        meow_events::ApprovalRequired {
            session_id: "s".to_owned(),
            call_id: "c".to_owned(),
            workspace: None,
            parent_session_id: None,
            agent_id: None,
            agent_description: None,
            tool: "run_command".to_owned(),
            input: JsValue::new(json!({ "command": "rm -rf dist" })),
            diff: Some("--- a\n+++ b\n".to_owned()),
            risk: Some(CommandRisk {
                level: CommandRiskLevel::High,
                categories: vec![CommandRiskCategory::RecursiveDelete],
                reasons: vec!["递归删除目录".to_owned()],
            }),
            stale: Some(true),
            kind: Some(ApprovalKind::Tool),
            command: Some("rm -rf dist".to_owned()),
            hook_event: Some("PreToolUse".to_owned()),
            matcher: Some("run_command".to_owned()),
            source: Some("settings.json".to_owned()),
            hook_reason: Some("需要人工确认".to_owned()),
            sandbox_escape: Some(meow_events::SandboxEscape {
                command: "pnpm i".to_owned(),
                detail: "写入被沙箱拒绝".to_owned(),
            }),
        },
    ));
    assert_eq!(
        approval.to_json_string(),
        r#"{"type":"approval_required","callId":"c","sessionId":"s","tool":"run_command","input":{"command":"rm -rf dist"},"diff":"--- a\n+++ b\n","risk":{"level":"high","categories":["recursive_delete"],"reasons":["递归删除目录"]},"stale":true,"kind":"tool","command":"rm -rf dist","hookEvent":"PreToolUse","matcher":"run_command","source":"settings.json","hookReason":"需要人工确认","sandboxEscape":{"command":"pnpm i","detail":"写入被沙箱拒绝"}}"#
    );

    let plan = MeowEvent::new(EventPayload::PlanUpdated(meow_events::PlanUpdated {
        session_id: "s".to_owned(),
        steps: vec![PlanStep {
            title: "读源码".to_owned(),
            status: PlanStepStatus::InProgress,
        }],
        explanation: Some("先摸清现状".to_owned()),
    }));
    assert_eq!(
        plan.to_json_string(),
        r#"{"type":"plan_updated","sessionId":"s","steps":[{"title":"读源码","status":"in_progress"}],"explanation":"先摸清现状"}"#
    );

    let usage = MeowEvent::new(EventPayload::Usage(meow_events::Usage {
        session_id: "s".to_owned(),
        round_id: "r".to_owned(),
        r#final: Some(true),
        retracted: None,
        source: Some(UsageSource::Chat),
        model: Some("claude-x".to_owned()),
        input_tokens: None,
        uncached_input_tokens: None,
        output_tokens: None,
        cache_read_tokens: None,
        cache_write_tokens: None,
        cache_state: None,
        cache_reason: None,
    }));
    assert_eq!(
        usage.to_json_string(),
        r#"{"type":"usage","sessionId":"s","roundId":"r","final":true,"source":"chat","model":"claude-x"}"#
    );
}

/// 未知 type 直接报错，不猜。
#[test]
fn 未知_type_报错() {
    let error = MeowEvent::from_json_str(r#"{"type":"workspace_changed","root":"/tmp"}"#)
        .expect_err("未知 type 必须报错");
    assert!(
        error.to_string().contains("未知的 MeowEvent type"),
        "错误信息应点明未知 type：{error}"
    );

    let missing = MeowEvent::from_json_str(r#"{"sessionId":"s"}"#).expect_err("缺 type 必须报错");
    assert!(missing.to_string().contains("缺少 type"), "{missing}");
}
