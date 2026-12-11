//! 契约：Rust 重放 `scripts/rust-cache-contract.mjs` 录下的缓存诊断矩阵，
//! 每个返回值按 JS 的 `JSON.stringify` 序列化后与 Node 的录制文本**逐字节**相等。
//!
//! - 录制：`node scripts/rust-cache-contract.mjs record`
//!   → `meowcode-rs/fixtures/cache/cases.json`（每条入参 / 输出各存一份 `JSON.stringify` 原文）；
//! - 只比 Node：`node scripts/rust-cache-contract.mjs check`；
//! - 本文件比 Rust 与录制：字段有无（`reason` 缺省不出现）、键序（`state` → `reason`）、
//!   reason 文案与分段后缀任一漂移都会在这里炸出来。
//!
//! 矩阵必须覆盖 3 个协议 × 有无 `cacheReadTokens` × `prefixChanged` 变/不变，
//! 且 `classifyCache` 用例不少于 200 条 —— 两件事都在本文件里断言。

use std::collections::BTreeSet;

use meow_context::cache_diagnostics::{
    ApiFormat, CacheObservation, CacheOptions, classify_cache, resolve_min_cacheable_tokens,
};
use meow_context::js;
use serde::Deserialize;
use serde_json::Value;

const CASES_JSON: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../fixtures/cache/cases.json"
));

/// 矩阵缩水说明有人删了用例。
const MIN_CLASSIFY_CASES: usize = 200;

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
    /// 每条实参各一份 `JSON.stringify` 的原文（第一个元素 = 输入观测）。
    args: Vec<String>,
    /// `JSON.stringify(result)` 的原文。
    output: String,
}

fn fixture() -> Fixture {
    let fixture: Fixture = serde_json::from_str(CASES_JSON)
        .unwrap_or_else(|error| panic!("cases.json 不是合法 JSON：{error}"));
    assert_eq!(fixture.generated_by, "scripts/rust-cache-contract.mjs");
    assert_eq!(fixture.source, "dist/agent/cache-diagnostics.js");
    assert_eq!(
        fixture.count,
        fixture.cases.len(),
        "cases.json 的 count 与用例数不一致"
    );
    fixture
}

fn args_of(case: &FixtureCase) -> Vec<Value> {
    case.args
        .iter()
        .map(|arg| {
            serde_json::from_str(arg).unwrap_or_else(|error| {
                panic!("{}: 实参不是合法 JSON（{arg}）：{error}", case.name)
            })
        })
        .collect()
}

/// 按录制文本回放一条用例，返回 Rust 侧的 `JSON.stringify` 结果。
fn replay(case: &FixtureCase) -> String {
    let args = args_of(case);
    match case.function.as_str() {
        "classifyCache" => {
            let input: CacheObservation =
                serde_json::from_value(args[0].clone()).unwrap_or_else(|error| {
                    panic!("{}: 入参不是 CacheObservation：{error}", case.name)
                });
            let options = match args.get(1) {
                None | Some(Value::Null) => CacheOptions::default(),
                Some(value) => serde_json::from_value(value.clone())
                    .unwrap_or_else(|error| panic!("{}: options 不合法：{error}", case.name)),
            };
            serde_json::to_string(&classify_cache(&input, options))
                .expect("CacheVerdict 应该总能序列化")
        }
        "resolveMinCacheableTokens" => {
            let protocol: ApiFormat = serde_json::from_value(args[0].clone())
                .unwrap_or_else(|error| panic!("{}: 协议不合法：{error}", case.name));
            let model = args
                .get(1)
                .and_then(Value::as_str)
                .unwrap_or_else(|| panic!("{}: model 必须是字符串", case.name));
            js::number_to_string(resolve_min_cacheable_tokens(protocol, model))
        }
        other => panic!("{}: fixture 里出现了未移植的函数 {other}", case.name),
    }
}

#[test]
fn replay_matches_node_recording() {
    let fixture = fixture();
    let mut classify_cases = 0;
    for case in &fixture.cases {
        if case.function == "classifyCache" {
            classify_cases += 1;
        }
        assert_eq!(
            replay(case),
            case.output,
            "{} 与 Node 录制不一致",
            case.name
        );
    }
    assert!(
        classify_cases >= MIN_CLASSIFY_CASES,
        "classifyCache 只有 {classify_cases} 条用例，至少 {MIN_CLASSIFY_CASES} 条"
    );
}

#[test]
fn matrix_covers_protocols_read_and_prefix() {
    let fixture = fixture();
    let mut combos = BTreeSet::new();
    for case in &fixture.cases {
        if case.function != "classifyCache" {
            continue;
        }
        let args = args_of(case);
        let input = args[0]
            .as_object()
            .unwrap_or_else(|| panic!("{}: 入参必须是对象", case.name));
        let protocol = input
            .get("protocol")
            .and_then(Value::as_str)
            .unwrap_or_else(|| panic!("{}: 缺少 protocol", case.name));
        // null / 缺键都算「无缓存读」；只有 number 算「有缓存读」。
        let has_read = matches!(input.get("cacheReadTokens"), Some(Value::Number(_)));
        let prefix_changed = input
            .get("prefixChanged")
            .and_then(Value::as_bool)
            .unwrap_or_else(|| panic!("{}: 缺少 prefixChanged", case.name));
        combos.insert((protocol.to_owned(), has_read, prefix_changed));
    }
    for protocol in [
        "anthropic-messages",
        "openai-chat-completions",
        "openai-responses",
    ] {
        for has_read in [true, false] {
            for prefix_changed in [true, false] {
                assert!(
                    combos.contains(&(protocol.to_owned(), has_read, prefix_changed)),
                    "矩阵缺少 {protocol} × cacheRead={has_read} × prefixChanged={prefix_changed}"
                );
            }
        }
    }
}

/// 把两条最容易写错的隐式语义钉在录制原文上：`undefined` ≠ 0，以及协议兜底不同。
#[test]
fn recorded_semantics_pin_undefined_zero_and_protocol() {
    let fixture = fixture();
    let by_name = |name: &str| {
        fixture
            .cases
            .iter()
            .find(|case| case.name == name)
            .map(|case| case.output.as_str())
            .unwrap_or_else(|| panic!("fixture 缺少用例 {name}"))
    };
    assert_eq!(
        by_name("classifyCache.not-reported.openai-chat.plain"),
        r#"{"state":"unknown","reason":"not_reported"}"#
    );
    assert_eq!(
        by_name("classifyCache.miss.openai-chat.prefix-stable.seen.tokens-10000"),
        r#"{"state":"unsupported","reason":"stable_prefix_no_cached_tokens"}"#
    );
    assert_eq!(
        by_name("classifyCache.miss.anthropic.prefix-stable.seen.tokens-10000"),
        r#"{"state":"unsupported","reason":"no_cache_write"}"#
    );
}
