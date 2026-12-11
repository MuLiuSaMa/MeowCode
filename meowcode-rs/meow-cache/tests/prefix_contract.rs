//! 契约：Rust 重放 `scripts/rust-cache-contract.mjs` 录下的「多轮请求」前缀诊断矩阵，
//! 每步输出按 JS 的 `JSON.stringify` 序列化后与 Node 的录制文本**逐字节**相等。
//!
//! - 录制：`node scripts/rust-cache-contract.mjs record`
//!   → `meowcode-rs/fixtures/cache/prefix-cases.json`；
//! - 本文件比 Rust 与录制：请求键、逐段 / 逐工具指纹、`changedSegments`、diff 的字段有无
//!   与键序、以及 `cacheState` / `cacheReason` 的优先级，任一漂移都会在这里炸出来。
//!
//! 矩阵必须覆盖连续多轮、各段变化/不变、工具目录增删改写、system 分段变化、会话切换
//! 与基线 LRU，且用例不少于 120 条 —— 两件事都在本文件里断言。

use meow_cache::{CacheDiagnostics, RequestInput, UsageReport};
use meow_context::cache_diagnostics::{ApiFormat, CacheTtl};
use meow_context::js;
use meow_context::prefix::PrefixSnapshot;
use serde::Deserialize;
use serde_json::Value;

const PREFIX_CASES_JSON: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../fixtures/cache/prefix-cases.json"
));

/// 矩阵缩水说明有人删了用例。
const MIN_PREFIX_CASES: usize = 120;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Fixture {
    generated_by: String,
    source: String,
    count: usize,
    cases: Vec<FixtureCase>,
}

#[derive(Deserialize)]
struct FixtureCase {
    name: String,
    #[serde(rename = "fn")]
    function: String,
    /// 单个实参：`JSON.stringify({ steps })` 的原文。
    args: Vec<String>,
    /// `JSON.stringify(outputs)` 的原文（每个步骤一条）。
    output: String,
}

#[derive(Deserialize)]
struct Scenario {
    steps: Vec<Step>,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
enum Step {
    Begin(BeginStep),
    Rebase(RebaseStep),
    Usage(UsageStep),
    SwitchSession,
    SetReasonOverride { reason: String },
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BeginStep {
    session_id: String,
    provider_id: String,
    now_ms: f64,
    messages: Vec<Value>,
    tools: Vec<Value>,
    meta: Vec<(String, String)>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RebaseStep {
    session_id: String,
    provider_id: String,
    now_ms: f64,
    messages: Vec<Value>,
    tools: Vec<Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct UsageStep {
    session_id: String,
    provider_id: String,
    protocol: ApiFormat,
    model: String,
    cache_ttl: Option<CacheTtl>,
    cache_read_tokens: Option<f64>,
    cache_write_tokens: Option<f64>,
    input_tokens: Option<f64>,
}

fn fixture() -> Fixture {
    let fixture: Fixture = serde_json::from_str(PREFIX_CASES_JSON)
        .unwrap_or_else(|error| panic!("prefix-cases.json 不是合法 JSON：{error}"));
    assert_eq!(fixture.generated_by, "scripts/rust-cache-contract.mjs");
    assert_eq!(fixture.source, "dist/agent/cache-diagnostics.js");
    assert_eq!(
        fixture.count,
        fixture.cases.len(),
        "prefix-cases.json 的 count 与用例数不一致"
    );
    assert!(
        fixture.cases.len() >= MIN_PREFIX_CASES,
        "前缀状态机用例只有 {} 条，至少 {MIN_PREFIX_CASES} 条",
        fixture.cases.len()
    );
    fixture
}

/// 把一串步骤跑一遍状态机，返回逐步输出（与 Node 侧 `runPrefixScenario` 一一对应）。
fn replay(scenario: &Scenario) -> Value {
    let mut diagnostics = CacheDiagnostics::new();
    let mut outputs: Vec<Value> = Vec::new();
    let mut last_begin: Option<PrefixSnapshot> = None;
    for step in &scenario.steps {
        match step {
            Step::Begin(begin) => {
                let prefix = diagnostics.note_request_start(&RequestInput {
                    session_id: &begin.session_id,
                    provider_id: &begin.provider_id,
                    now_ms: begin.now_ms,
                    messages: &begin.messages,
                    tools: &begin.tools,
                    meta: &begin.meta,
                });
                outputs.push(prefix.to_value());
                last_begin = Some(prefix.snapshot);
            }
            Step::Rebase(rebase) => {
                // Node 的 `before` 由调用方持有：场景里就是上一次 begin 的快照。
                let before = last_begin
                    .as_ref()
                    .expect("rebase 步骤之前必须有 begin 步骤");
                let rebased = diagnostics.rebase_request_meta(
                    &RequestInput {
                        session_id: &rebase.session_id,
                        provider_id: &rebase.provider_id,
                        now_ms: rebase.now_ms,
                        messages: &rebase.messages,
                        tools: &rebase.tools,
                        // 改写步骤不重算计划元信息（Node 沿用改写前的 meta）。
                        meta: &[],
                    },
                    before,
                );
                outputs.push(Value::Bool(rebased));
            }
            Step::Usage(usage) => {
                let report = diagnostics.report_usage(&UsageReport {
                    session_id: &usage.session_id,
                    provider_id: &usage.provider_id,
                    protocol: usage.protocol,
                    model: &usage.model,
                    cache_ttl: usage.cache_ttl,
                    cache_read_tokens: usage.cache_read_tokens,
                    cache_write_tokens: usage.cache_write_tokens,
                    input_tokens: usage.input_tokens,
                });
                outputs.push(match report {
                    Some(report) => report.to_value(),
                    None => Value::Null,
                });
            }
            Step::SwitchSession => {
                diagnostics.switch_session();
                outputs.push(Value::Null);
            }
            Step::SetReasonOverride { reason } => {
                diagnostics.set_reason_override(reason);
                outputs.push(Value::Null);
            }
        }
    }
    Value::Array(outputs)
}

/// 关键分支没覆盖到（例如有人把会话切换或 plugin_rewrite 的用例删了）也要炸。
fn assert_coverage(cases: &[FixtureCase]) {
    let joined = cases
        .iter()
        .map(|case| case.output.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    for marker in [
        "plugin_rewrite",
        "prefix_changed:plugin_rewrite",
        "system_count",
        "system[0]",
        "system[1]",
        "tools[read_file]",
        "prefix_changed:tools",
        "first_request",
        "idle_exceeded_ttl",
        "write_no_readback",
        "below_cache_granularity",
        "not_reported",
    ] {
        assert!(joined.contains(marker), "前缀矩阵缺少分支 {marker}");
    }
}

#[test]
fn replays_the_recorded_prefix_state() {
    let fixture = fixture();
    for case in &fixture.cases {
        assert_eq!(
            case.function, "cacheDiagnostics",
            "{} 的函数名不对",
            case.name
        );
        assert_eq!(case.args.len(), 1, "{} 的实参个数不对", case.name);
        let scenario: Scenario = serde_json::from_str(&case.args[0])
            .unwrap_or_else(|error| panic!("{}：步骤不是合法 JSON：{error}", case.name));
        assert_eq!(
            js::stringify(&replay(&scenario)),
            case.output,
            "{} 与 Node 录制不一致",
            case.name
        );
    }
    assert_coverage(&fixture.cases);
}

/// 基线容量是 LRU 16：第 17 个「会话 × provider」把第一个挤出去。
#[test]
fn baseline_keeps_at_most_sixteen_keys() {
    let mut diagnostics = CacheDiagnostics::new();
    for index in 0..17 {
        let session = format!("session-{index}");
        diagnostics.note_request_start(&RequestInput {
            session_id: &session,
            provider_id: "provider",
            now_ms: index as f64,
            messages: &[],
            tools: &[],
            meta: &[],
        });
    }
    assert_eq!(
        diagnostics.baseline_len(),
        meow_cache::PREFIX_META_LIMIT,
        "基线应停在容量上限"
    );
}

/// Node 会跳过 content 为空的 system 消息（`!message.content`），非字符串 content
/// 在 Node 里会把数组喂给 `hash.update` 直接抛错 —— 这里按「没有」处理。
#[test]
fn system_segments_skip_empty_and_non_string_content() {
    let messages = vec![
        serde_json::json!({"role": "system", "content": "a"}),
        serde_json::json!({"role": "system", "content": ""}),
        serde_json::json!({"role": "system"}),
        serde_json::json!({"role": "system", "content": [{"type": "text", "text": "b"}]}),
        serde_json::json!({"role": "user", "content": "c"}),
    ];
    assert_eq!(meow_cache::system_texts(&messages), vec!["a".to_owned()]);
}
